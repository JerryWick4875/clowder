//! A preview is one short-lived, browser-local confirmation of a fixed target.
//! The only mutation is the Server-side reservation. No Git or GitHub writes.
use super::*;
use crate::db::development::{Binding, DevelopmentTask, Phase, Target, Ticket};
use clowder_protocol::{WorktreePermit, WorktreeProbe};
use std::time::Instant;

#[derive(serde::Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Action {
    Inspect,
    Confirm,
    Lookup,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::server) struct Input {
    action: Action,
    request_id: String,
    revision: String,
    repo: String,
    number: i64,
    ticket_digest: Option<String>,
    confirmation: Option<String>,
}

pub(super) struct Confirmation {
    login: i64,
    request_id: String,
    digest: String,
    target: Target,
    expires: Instant,
}

pub(super) fn digest(ticket: &Value) -> String {
    format!("{:x}", Sha256::digest(ticket.to_string()))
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
    {
        return denied();
    }
    if let Err(error) = require_browser_mutation(&headers, &uri, &context) {
        return error;
    }
    let Ok(StrictJson(input)) = invalid_json(payload) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    if input.revision != trial.revision || input.repo != registration.repo {
        return denied();
    }
    if !(1..=9_007_199_254_740_991).contains(&input.number)
        || !clowder_protocol::is_valid_chat_request_id(&input.request_id)
        || clowder_github::contains_secret(&input.request_id)
        || (input.action == Action::Confirm) != input.confirmation.is_some()
        || (input.action != Action::Lookup) != input.ticket_digest.is_some()
    {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let owner = context.account_id;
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
        let review = b.authority_revision != trial.authority
            || !state
                .targets
                .is_generation_current(&b.environment_id, b.generation)
            || task.phase != Phase::Waiting;
        return input.recorded(&task, review);
    }
    let Ok(_slot) = trial.permits.try_acquire() else {
        return rate_limited(1);
    };
    let check = trial.reserve(&state, p, browser.session_id, &input);
    match tokio::time::timeout(Duration::from_secs(21), check).await {
        Ok(Some(response)) => response,
        _ => error_response(StatusCode::CONFLICT, "unverified"),
    }
}

impl Trial {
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
            {
                return None;
            }
            Some(c)
        } else {
            None
        };
        let owner = self.registration.account_id;
        let tasks = state.store.development_tasks();
        tasks.check_root(owner, p).ok()?;
        let read = self
            .registration
            .preview(input.number as u64, |path| self.get(path));
        let ticket = tokio::time::timeout(Duration::from_secs(15), read)
            .await
            .ok()??;
        if ticket["candidate"] != true || &digest(&ticket) != expected {
            return None;
        }
        let version = state
            .targets
            .inspect_worktree(WorktreeProbe {
                request_id: auth::generate_token(),
                generation,
                permit: p.clone(),
            })
            .await
            .ok()?;
        let target = Target {
            ticket: Ticket {
                host: "github.com".into(),
                repository_id: p.repo_id,
                number: input.number,
                ticket_id: ticket["issue_id"].as_str()?.parse().ok()?,
            },
            binding: Binding {
                session_id: p.session_id.clone(),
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
        state
            .targets
            .with_generation_current(&p.environment_id, generation, || {
                if let Some(c) = prior {
                    if c.target != target || Instant::now() >= c.expires {
                        return None;
                    }
                    let saved = state
                        .store
                        .development_tasks()
                        .bind(owner, login, &input.request_id, &target)
                        .ok()?;
                    return Some(input.recorded(&saved.task, false));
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
                pending.insert(
                    key,
                    Confirmation {
                        login,
                        request_id: input.request_id.clone(),
                        digest: expected.clone(),
                        target,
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

    fn recorded(&self, task: &DevelopmentTask, review: bool) -> Response {
        let mut value = self.view(&task.target.binding);
        value["task_id"] = json!(task.task_id);
        value["bound_request"] = json!(task.request_id);
        value["needs_review"] = json!(review);
        Json(value).into_response()
    }
}
