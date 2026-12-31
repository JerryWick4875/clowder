//! A preview is one short-lived, browser-local confirmation of a fixed target.
//! Claims require separate approval and only run against the local sandbox.
pub(super) mod batch;
mod claim;
mod creation;
mod development;
mod overview;
pub(super) mod release;
pub(super) mod report;
use super::*;
use crate::db::development::{Binding, Claim, DevelopmentTask, Phase, Target, Ticket};
use clowder_protocol::{WorktreePermit, WorktreeProbe};
use std::time::Instant;

#[derive(serde::Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Action {
    InspectBatch,
    StartBatch,
    BatchStatus,
    PauseBatch,
    ResumeBatch,
    InspectRelease,
    ReleaseWorktree,
    InspectCreation,
    CreateWorktree,
    LookupCreation,
    InspectDevelopment,
    AuthorizeDevelopment,
    LookupDevelopment,
    RunPatch,
    PatchInbox,
    Inspect,
    Confirm,
    Lookup,
    Overview,
    Oversight,
    InspectClaim,
    Claim,
    Report,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::server) struct Input {
    action: Action,
    request_id: String,
    revision: String,
    repo: String,
    #[serde(default)]
    number: i64,
    ticket_digest: Option<String>,
    confirmation: Option<String>,
    approvals: Option<Value>,
    patch: Option<development::Command>,
    development_v1: Option<clowder_protocol::DevelopmentScope>,
    report: Option<report::Request>,
}

pub(super) struct Confirmation {
    login: i64,
    request_id: String,
    digest: String,
    target: Target,
    claim: Option<(DevelopmentTask, Claim)>,
    expires: Instant,
}

pub(super) fn digest(ticket: &Value) -> String {
    format!("{:x}", Sha256::digest(ticket.to_string()))
}

async fn read_input(
    headers: HeaderMap,
    body: axum::body::Body,
    patch_enabled: bool,
) -> Option<Input> {
    use axum::extract::FromRequest;
    // Count actual bytes, including chunked requests. The browser escapes
    // quotes, backslashes, tabs and line breaks in the echoed unified diff.
    let limit = if patch_enabled {
        LOGIN_BODY_LIMIT + 2 * clowder_protocol::MAX_PATCH_DIFF_BYTES
    } else {
        LOGIN_BODY_LIMIT
    };
    let bytes = axum::body::to_bytes(body, limit).await.ok()?;
    let oversized = bytes.len() > LOGIN_BODY_LIMIT;
    // Retain Axum's JSON media-type check and the duplicate-key rejection.
    let mut request = Request::new(axum::body::Body::from(bytes));
    *request.headers_mut() = headers;
    let Json(StrictJson(input)) = Json::<StrictJson<Input>>::from_request(request, &())
        .await
        .ok()?;
    if oversized {
        let answer = input.patch.as_ref()?.answer.as_ref()?;
        if input.action != Action::RunPatch
            || answer.patch.diff.len() > clowder_protocol::MAX_PATCH_DIFF_BYTES
        {
            return None;
        }
    }
    Some(input)
}

pub(in crate::server) async fn handle(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    trial: Option<Extension<Arc<Trial>>>,
    headers: HeaderMap,
    uri: Uri,
    body: axum::body::Body,
) -> Response {
    let denied = || error_response(StatusCode::FORBIDDEN, "forbidden");
    let (Some(Extension(trial)), Some(browser)) = (trial, context.browser()) else {
        return denied();
    };
    let registration = &trial.registration;
    if !matches!(browser.transport, Transport::Https)
        || context.account_id != registration.account_id
        || context.username != registration.username
    {
        return denied();
    }
    if let Err(error) = require_browser_mutation(&headers, &uri, &context) {
        return error;
    }
    let Some(input) = read_input(headers, body, registration.development_patch_v1).await else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let Some(trial) = trial.select(input.number) else {
        return denied();
    };
    let registration = &trial.registration;
    let Some(p) = registration.binding.as_ref() else {
        return denied();
    };
    if input.revision != trial.revision || input.repo != registration.repo {
        return denied();
    }
    if registration.batch_v1.is_some() {
        return trial
            .batch_request(&state, browser.session_id, &input)
            .await
            .unwrap_or_else(|| error_response(StatusCode::CONFLICT, "unverified"));
    }
    if matches!(
        input.action,
        Action::InspectBatch
            | Action::StartBatch
            | Action::BatchStatus
            | Action::PauseBatch
            | Action::ResumeBatch
    ) {
        return denied();
    }
    let developing = matches!(
        input.action,
        Action::InspectDevelopment
            | Action::AuthorizeDevelopment
            | Action::LookupDevelopment
            | Action::RunPatch
            | Action::PatchInbox
    );
    let releasing = matches!(
        input.action,
        Action::InspectRelease | Action::ReleaseWorktree
    );
    let creating = releasing
        || matches!(
            input.action,
            Action::InspectCreation | Action::CreateWorktree | Action::LookupCreation
        );
    if releasing && (!registration.worktree_release_v1 || uri.query().is_some())
        || creating != registration.task_worktree_v1.is_some()
        || developing != registration.development_v1.is_some()
        || (input.action == Action::RunPatch) != input.patch.is_some()
        || matches!(input.action, Action::RunPatch | Action::PatchInbox)
            && !registration.development_patch_v1
        || (input.action == Action::AuthorizeDevelopment) != input.development_v1.is_some()
        || input.development_v1.is_some() && input.development_v1 != registration.development_v1
    {
        return denied();
    }
    let valid_number = match input.action {
        Action::Overview | Action::Oversight | Action::PatchInbox => input.number == 0,
        _ => (1..=9_007_199_254_740_991).contains(&input.number),
    };
    if !valid_number
        || !clowder_protocol::is_valid_chat_request_id(&input.request_id)
        || clowder_github::contains_secret(&input.request_id)
        || matches!(
            input.action,
            Action::Confirm
                | Action::Claim
                | Action::AuthorizeDevelopment
                | Action::CreateWorktree
                | Action::ReleaseWorktree
        ) != input.confirmation.is_some()
        || (input.action == Action::Claim) != input.approvals.is_some()
        || (input.action == Action::Report) != input.report.is_some()
        || (!matches!(
            input.action,
            Action::Lookup
                | Action::InspectRelease
                | Action::ReleaseWorktree
                | Action::LookupDevelopment
                | Action::LookupCreation
                | Action::RunPatch
                | Action::PatchInbox
                | Action::Overview
                | Action::Oversight
                | Action::Report
        )) != input.ticket_digest.is_some()
    {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let claiming = matches!(input.action, Action::InspectClaim | Action::Claim);
    if claiming && registration.claim_sandbox.is_none() {
        return denied();
    }
    let Ok(_slot) = trial.permits.try_acquire() else {
        return rate_limited(1);
    };
    let owner = context.account_id;
    if input.action == Action::PatchInbox {
        return trial
            .patch_inbox(&state, browser.session_id)
            .unwrap_or_else(denied);
    }
    // A trial has one development target. Queue competing reads before
    // loading the revision, outside the deadline for each live inspection.
    let _inspection = if creating || developing && input.action != Action::RunPatch {
        Some(trial.inspection.lock().await)
    } else {
        None
    };
    if releasing {
        return match tokio::time::timeout(
            Duration::from_secs(21),
            trial.release(&state, browser.session_id, &input),
        )
        .await
        {
            Ok(Some(response)) => response,
            _ => error_response(StatusCode::CONFLICT, "unverified"),
        };
    }
    if creating {
        let tasks = state.store.development_tasks();
        let stored = if input.action == Action::LookupCreation {
            tasks.for_ticket(owner, p.repo_id, input.number)
        } else {
            tasks.by_request(owner, &input.request_id)
        };
        match stored {
            Ok(Some(task)) if input.action != Action::InspectCreation => {
                return trial
                    .lookup_creation(&state, browser.session_id, &input, task)
                    .await
                    .unwrap_or_else(|| error_response(StatusCode::NOT_FOUND, "not_found"));
            }
            Ok(None) if input.action != Action::LookupCreation => {}
            _ => return error_response(StatusCode::NOT_FOUND, "not_found"),
        }
    }
    if developing {
        match state
            .store
            .development_tasks()
            .by_request(owner, &input.request_id)
        {
            Ok(Some(task)) if input.action != Action::InspectDevelopment => {
                return trial
                    .lookup_development(&state, browser.session_id, &input, &task)
                    .await
                    .unwrap_or_else(|| error_response(StatusCode::NOT_FOUND, "not_found"));
            }
            Ok(None)
                if matches!(
                    input.action,
                    Action::InspectDevelopment | Action::AuthorizeDevelopment
                ) => {}
            _ => return error_response(StatusCode::NOT_FOUND, "not_found"),
        }
    }
    if matches!(input.action, Action::Overview | Action::Oversight) {
        return trial
            .overview(&state, browser.session_id, &input)
            .await
            .map(|body| ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response())
            .unwrap_or_else(|| error_response(StatusCode::CONFLICT, "unverified"));
    }
    if let Some(request) = &input.report {
        if !registration
            .claim_sandbox
            .as_ref()
            .is_some_and(|s| s.reports && s.number == input.number)
        {
            return denied();
        }
        let operation = trial.report(&state, browser.session_id, &input, request);
        return match tokio::time::timeout(Duration::from_secs(30), operation).await {
            Ok(Some(response)) => response,
            _ => error_response(StatusCode::CONFLICT, "unverified"),
        };
    }
    if input.action == Action::Lookup {
        let Ok(Some(task)) =
            state
                .store
                .development_tasks()
                .for_ticket(owner, p.repo_id, input.number)
        else {
            return error_response(StatusCode::NOT_FOUND, "not_found");
        };
        let b = &task.target.binding;
        if b.session_id != p.session_id
            || b.environment_id != p.environment_id
            || b.instance_id != p.instance_id
            || b.directory != p.directory
            || b.system_account != p.system_account
        {
            return error_response(StatusCode::NOT_FOUND, "not_found");
        }
        if task.claim.is_some() {
            let lookup = trial.claim_view(&state, browser.session_id, &input, &task);
            return match tokio::time::timeout(Duration::from_secs(20), lookup).await {
                Ok(Some(response)) => response,
                _ => error_response(StatusCode::CONFLICT, "unverified"),
            };
        }
        let review = b.authority_revision != trial.authority
            || !state
                .targets
                .is_generation_current(&b.environment_id, b.generation)
            || task.phase != Phase::Waiting;
        let Ok(bound) = state.store.development_tasks().bound_request(owner, &task) else {
            return denied();
        };
        return input.recorded(&task, review, registration, &bound);
    }
    let check = trial.reserve(&state, p, browser.session_id, &input);
    match tokio::time::timeout(Duration::from_secs(if claiming { 60 } else { 21 }), check).await {
        Ok(Some(response)) => response,
        _ => error_response(StatusCode::CONFLICT, "unverified"),
    }
}

fn comment_limit(state: &AppState, login: i64) -> Option<Response> {
    state
        .store
        .is_login_session_valid(login, auth::now_unix_secs())
        .ok()?
        .then(|| error_response(StatusCode::CONFLICT, "claim_comment_limit"))
}

impl Trial {
    async fn inspect_target(
        &self,
        state: &AppState,
        p: &WorktreePermit,
        generation: u64,
        number: i64,
        ticket: &Value,
        prior_session: Option<&str>,
    ) -> Option<Target> {
        let scope = self.registration.development_v1.as_ref();
        let grant = self.registration.task_worktree_v1.as_ref();
        let mut probe = WorktreeProbe {
            request_id: auth::generate_token(),
            generation,
            permit: p.clone(),
        };
        let (version, session_id) = if scope.is_some() || grant.is_some() {
            if ticket["parent"]["state"] != "open" {
                return None;
            }
            let session_id = prior_session
                .map(str::to_owned)
                .unwrap_or_else(|| format!("dev_{:032x}", rand::random::<u128>()));
            probe.permit.session_id.clone_from(&session_id);
            let version = if let Some(scope) = scope {
                self.inspect_scope(state, probe, scope).await?
            } else {
                self.inspect_creation(state, probe, number).await?
            };
            (version, session_id)
        } else {
            (
                state.targets.inspect_worktree(probe).await.ok()?,
                p.session_id.clone(),
            )
        };
        let mut target = Target {
            ticket: Ticket {
                host: "github.com".into(),
                repository_id: p.repo_id,
                number,
                ticket_id: ticket["issue_id"].as_str()?.parse().ok()?,
            },
            binding: Binding {
                session_id,
                environment_id: p.environment_id.clone(),
                instance_id: p.instance_id.clone(),
                system_account: p.system_account.clone(),
                directory: p.directory.clone(),
                worktree: p.directories[1],
                git_dir: p.directories[2],
                common_dir: p.directories[3],
                branch: p.branch.clone(),
                base: version.head.clone(),
                head: version.head,
                tree: version.tree,
                manifest: version.manifest,
                generation,
                authority_revision: self.authority,
            },
        };
        if let Some(grant) = grant {
            let (id, name) = grant.target(p.repo_id, number)?;
            if target.ticket.ticket_id != id {
                return None;
            }
            let b = &mut target.binding;
            b.directory = format!("{}/{name}", p.project);
            b.branch = name;
            b.worktree = (0, id as u64);
            b.git_dir = (0, id as u64);
        }
        Some(target)
    }

    async fn reserve(
        &self,
        state: &AppState,
        p: &WorktreePermit,
        login: i64,
        input: &Input,
    ) -> Option<Response> {
        let generation = state.presence.current_generation(&p.environment_id)?;
        let expected = input.ticket_digest.as_ref()?;
        let prior = if let Some(key) = &input.confirmation {
            let c = self.pending.lock().ok()?.remove(key)?;
            if c.login != login
                || c.request_id != input.request_id
                || &c.digest != expected
                || c.expires <= Instant::now()
                || c.target.binding.generation != generation
                || c.target.ticket.number != input.number
                || c.claim.is_some() != (input.action == Action::Claim)
            {
                return None;
            }
            Some(c)
        } else {
            None
        };
        let owner = self.registration.account_id;
        let tasks = state.store.development_tasks();
        let scope = self.registration.development_v1.as_ref();
        let grant = self.registration.task_worktree_v1.as_ref();
        if scope.is_none() && grant.is_none() {
            tasks.check_root(owner, p).ok()?;
        } else if tasks
            .for_ticket(owner, p.repo_id, input.number)
            .ok()?
            .is_some()
            || tasks.for_worktree(owner, p.directories[1]).ok()?.is_some()
        {
            return None;
        }
        let read = self
            .registration
            .preview(input.number as u64, |path| self.get(path));
        let Preview {
            ticket,
            can_comment,
            ..
        } = tokio::time::timeout(Duration::from_secs(15), read)
            .await
            .ok()??;
        if ticket["candidate"] != true || &digest(&ticket) != expected {
            return None;
        }
        if matches!(input.action, Action::InspectClaim | Action::Claim) && !can_comment {
            return comment_limit(state, login);
        }
        let target = self
            .inspect_target(
                state,
                p,
                generation,
                input.number,
                &ticket,
                prior.as_ref().map(|c| c.target.binding.session_id.as_str()),
            )
            .await?;
        if grant.is_some()
            && let Some(c) = prior.as_ref()
        {
            if c.target != target {
                return None;
            }
            return self.create_worktree(state, login, input, c).await;
        }
        if input.action == Action::Claim {
            let c = prior?;
            if c.target != target {
                return None;
            }
            return self.publish(state, login, input, c).await;
        }
        let patch_available = scope.is_some() && self.supports_patch(state, &target);
        state
            .targets
            .with_generation_current(&p.environment_id, generation, || {
                if let Some(c) = prior {
                    if c.target != target || Instant::now() >= c.expires {
                        return None;
                    }
                    if let Some(scope) = scope {
                        let authorization = crate::db::development::DevelopmentAuthorization {
                            login,
                            scope: scope.clone(),
                            digest: expected.clone(),
                            confirmation_hash: digest(&json!(input.confirmation.as_ref()?)),
                        };
                        let saved = state
                            .store
                            .development_tasks()
                            .authorize(owner, &input.request_id, &target, &authorization)
                            .ok()?;
                        return Some(input.authorized(&saved.task, scope, false, patch_available));
                    }
                    let saved = state
                        .store
                        .development_tasks()
                        .bind(owner, login, &input.request_id, &target)
                        .ok()?;
                    return Some(input.recorded(
                        &saved.task,
                        false,
                        &self.registration,
                        &saved.task.request_id,
                    ));
                }
                if !state
                    .store
                    .is_login_session_valid(login, auth::now_unix_secs())
                    .ok()?
                    || tasks.by_request(owner, &input.request_id).ok()?.is_some()
                {
                    return None;
                }
                let mut pending = self.pending.lock().ok()?;
                pending.retain(|_, c| c.expires > Instant::now());
                if pending.len() >= 32 || pending.values().any(|c| c.request_id == input.request_id)
                {
                    return None;
                }
                let key = auth::generate_token();
                let mut response = input.view(&target.binding);
                response["confirmation"] = json!(key);
                if grant.is_some() {
                    response["source"] = json!({"directory":p.directory,"branch":p.branch});
                }
                if let Some(scope) = scope {
                    response["development_v1"] = json!(scope);
                }
                let claim = if input.action == Action::InspectClaim {
                    let mock = self.registration.claim_sandbox.as_ref()?;
                    let task = tasks.for_ticket(owner, p.repo_id, input.number).ok()??;
                    if task.target != target
                        || task.revision != 1
                        || task.phase != Phase::Waiting
                        || ticket["parent"]["state"] != "open"
                    {
                        return None;
                    }
                    let plan = Claim {
                        bound_request: task.request_id.clone(),
                        request_id: input.request_id.clone(),
                        repo: p.repo.clone(),
                        actor: mock.actor.clone(),
                        actor_id: mock.actor_id,
                        digest: expected.clone(),
                        comment: format!(
                            "agent: Clowder/{} | branch: {} | started: {}",
                            input.request_id,
                            p.branch,
                            auth::now_unix_secs()
                        ),
                    };
                    response["task_id"] = json!(task.task_id);
                    response["bound_request"] = json!(plan.bound_request);
                    response["needs_review"] = json!(false);
                    response["actor"] = json!(plan.actor);
                    response["comment"] = json!(plan.comment);
                    Some((task, plan))
                } else {
                    None
                };
                pending.insert(
                    key,
                    Confirmation {
                        login,
                        request_id: input.request_id.clone(),
                        digest: expected.clone(),
                        target,
                        claim,
                        expires: Instant::now() + Duration::from_secs(120),
                    },
                );
                Some(Json(response).into_response())
            })?
    }
}

impl Input {
    fn view(&self, b: &Binding) -> Value {
        json!({
            "request_id": self.request_id,
            "repo": self.repo,
            "revision": self.revision,
            "number": self.number,
            "session_id": b.session_id,
            "environment_id": b.environment_id,
            "instance_id": b.instance_id,
            "system_account": b.system_account,
            "directory": b.directory,
            "branch": b.branch,
            "base": b.base,
            "generation": b.generation,
        })
    }

    fn recorded(
        &self,
        task: &DevelopmentTask,
        review: bool,
        registration: &Registration,
        bound: &str,
    ) -> Response {
        let mut value = self.view(&task.target.binding);
        value["task_id"] = json!(task.task_id);
        value["attempt_id"] = json!(task.attempt_id);
        value["bound_request"] = json!(bound);
        if registration.candidate_commit_v1.is_some() {
            value["candidate_commit_v1"] = json!(true);
        }
        if registration.candidate_push_v1.is_some() {
            value["candidate_push_v1"] = json!(true);
        }
        if let Some(recipe) = &registration.check_recipe {
            value["check_recipe"] = json!(recipe);
        }
        value["needs_review"] = json!(review);
        if registration.claim_sandbox.is_some() && !review && task.revision == 1 {
            value["can_claim"] = json!(true);
        }
        Json(value).into_response()
    }
}

#[test]
fn claim_checks_the_only_claim_comment_and_the_entire_original_candidate() {
    use crate::db::development::{Claim, ClaimEffect::Comment};
    let mut ticket = json!({"candidate":true,"reasons":[],"assignees":[],"assignee_ids":[],
        "labels":["ready-for-agent","type:ticket"], "latest_claim":null,"parent":{"state":"open"}});
    let plan = Claim {
        actor: "tester".into(),
        actor_id: 123,
        comment: "agent: task-1".into(),
        repo: "demo/client".into(),
        request_id: "one".into(),
        bound_request: "bind".into(),
        digest: digest(&ticket),
    };
    ticket["candidate"] = json!(false);
    ticket["assignees"] = json!(["tester"]);
    ticket["assignee_ids"] = json!([123]);
    ticket["labels"] = json!(["in-progress", "type:ticket"]);
    ticket["reasons"] = json!([
        "assigned",
        "missing_ready_label",
        "conflicting_labels",
        "claim_found"
    ]);
    ticket["latest_claim"] = json!({"author":"tester","id":42});
    let comments = json!([{"user":{"login":"tester","id":123},"body":"agent: task-1","id":42}]);
    let check = |ticket: Value, comments: &Value| claim::matches(&plan, Comment, ticket, comments);
    assert!(check(ticket.clone(), &comments));
    for key in [
        "parent",
        "labels",
        "assignees",
        "assignee_ids",
        "latest_claim",
    ] {
        let mut changed = ticket.clone();
        changed[key] = Value::Null;
        assert!(!check(changed, &comments), "{key}");
    }
    let mut rival = comments[0].clone();
    rival["body"] = json!("agent: task-2");
    assert!(!check(ticket.clone(), &json!([rival])));
    assert!(!check(ticket, &json!([rival, comments[0]])));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn patch_answer_allows_escaped_diff_without_raising_other_binding_limits() {
        let parse = |value: Value, enabled| {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            read_input(headers, axum::body::Body::from(value.to_string()), enabled)
        };
        let mut value = json!({
            "action": "run_patch", "revision": "v", "repo": "a/b", "request_id": "id",
            "patch": {
                "task_id": "task", "attempt_id": "attempt", "revision": 3,
                "answer": {
                    "decision": "reject",
                    "patch": {
                        "item": "i", "path": "src/main.rs", "before": "a", "after": "b",
                        "diff": "\"".repeat(clowder_protocol::MAX_PATCH_DIFF_BYTES)
                    }
                }
            }
        });
        assert!(value.to_string().len() > 2 * LOGIN_BODY_LIMIT);
        assert!(parse(value.clone(), true).await.is_some());
        assert!(parse(value.clone(), false).await.is_none());
        value["patch"]["answer"]["patch"]["diff"] =
            json!("x".repeat(clowder_protocol::MAX_PATCH_DIFF_BYTES + 1));
        assert!(parse(value.clone(), true).await.is_none());
        value["patch"]["answer"]["patch"]["diff"] = json!("x".repeat(32 * 1024));
        assert!(parse(value.clone(), true).await.is_none());
        value["patch"]["answer"] = Value::Null;
        value["request_id"] = json!("x".repeat(LOGIN_BODY_LIMIT));
        assert!(parse(value.clone(), true).await.is_none());
        value["action"] = json!("lookup_development");
        value["patch"] = Value::Null;
        assert!(parse(value, true).await.is_none());
    }
}
