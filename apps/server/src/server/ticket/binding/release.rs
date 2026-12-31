//! One fresh confirmation for an independently verified external delivery.
//! After reservation only the original journal entry can release the slot.
use super::*;
use clowder_protocol::{
    ReleaseAction, ReleaseIntent, ReleaseRequest, ReleaseStatus, WorktreeAction, WorktreeResult,
};

pub(in crate::server::ticket) struct Pending {
    login: i64,
    task: DevelopmentTask,
    request: Value,
    expires: Instant,
}

impl Trial {
    fn preview_release(
        &self,
        login: i64,
        task: &DevelopmentTask,
        request: Value,
    ) -> Option<String> {
        let mut previews = self.releases.lock().ok()?;
        previews.retain(|_, v| v.expires > Instant::now());
        if previews.len() >= 32
            || previews
                .values()
                .any(|v| v.request["operation"] == request["operation"])
        {
            return None;
        }
        let key = auth::generate_token();
        previews.insert(
            key.clone(),
            Pending {
                login,
                task: task.clone(),
                request,
                expires: Instant::now() + Duration::from_secs(120),
            },
        );
        Some(key)
    }

    pub(super) async fn release(
        &self,
        state: &AppState,
        login: i64,
        input: &Input,
    ) -> Option<Response> {
        let owner = self.registration.account_id;
        let p = self.registration.binding.as_ref()?;
        let db = state.store.development_tasks();
        let task = db.for_ticket(owner, p.repo_id, input.number).ok()??;
        let b = &task.target.binding;
        let mut bound = p.clone();
        bound.session_id.clone_from(&b.session_id);
        bound.directory.clone_from(&b.directory);
        db.check_root(owner, &bound).ok()?;
        let c = task.creation.as_ref()?;
        let grant = self.registration.task_worktree_v1.as_ref()?;
        let (ticket, name) = grant.target(p.repo_id, input.number)?;
        if c.batch.is_some()
            || c.registration != self.creation_registration()?
            || b.common_dir != p.directories[3]
            || b.branch != name
            || b.base != grant.base
            || b.directory != format!("{}/{name}", p.project)
            || task.target.ticket.ticket_id != ticket
        {
            return None;
        }
        let mut response = input.view(b);
        response["task_id"] = json!(task.task_id);
        response["attempt_id"] = json!(task.attempt_id);
        response["bound_request"] = json!(task.request_id);
        let confirm = input.confirmation.as_ref();
        if c.result
            != Some(WorktreeResult::Created {
                worktree: b.worktree,
                git_dir: b.git_dir,
            })
        {
            if confirm.is_some() {
                return None;
            }
            response["release"] = json!({"status":"unmanaged"});
            return Some(Json(response).into_response());
        }
        let saved = db.release(owner, &task).ok()?;
        let generation = state.presence.current_generation(&p.environment_id);
        let preview = if let Some(key) = confirm {
            if let Some(record) = &saved {
                if record["operation"] != input.request_id
                    || record["login"] != login
                    || record["approval"] != digest(&json!(key))
                {
                    return None;
                }
                None
            } else {
                let prior = self.releases.lock().ok()?.remove(key)?;
                if prior.login != login
                    || prior.request["operation"] != input.request_id
                    || prior.task != task
                {
                    return None;
                }
                Some(prior)
            }
        } else {
            None
        };
        let probe = |action| {
            let request = self.creation_request(&task, generation?, WorktreeAction::Lookup)?;
            Some(ReleaseRequest {
                creation: request,
                worktree: b.worktree,
                git_dir: b.git_dir,
                action,
            })
        };
        let mut view = json!({"status":"unavailable"});
        let mut pending = None;
        if let Some(command) = saved {
            pending = Some((task.clone(), command, true));
        } else if task.phase == Phase::Waiting
            && generation == Some(b.generation)
            && b.authority_revision == self.authority
            && let Some(reply) = state
                .targets
                .release_worktree(probe(ReleaseAction::Inspect)?)
                .await
        {
            view["bytes"] = json!(reply.bytes);
            match reply.status {
                ReleaseStatus::Changed => view["status"] = json!("changed"),
                ReleaseStatus::Busy => view["status"] = json!("busy"),
                ReleaseStatus::Clean(version)
                    if version.valid() && reply.bytes.is_some_and(|n| n < 1 << 53) =>
                {
                    view["status"] = json!("delivery");
                    if version.head != b.base
                        && let Some(delivery) = self.release_delivery(&task, &version).await
                    {
                        view["status"] = json!("evidence");
                        if delivery["archive"].is_string() {
                            let intent = ReleaseIntent {
                                operation: input.request_id.clone(),
                                generation: b.generation,
                                authority: self.authority,
                                revision: task.revision + 1,
                                version,
                                delivery: digest(&delivery),
                            };
                            let mut command = json!({"operation":intent.operation,"intent":intent,"login":login,
                                "bytes":reply.bytes,"pull":delivery["pull"],"sha":delivery["sha"]});
                            state.targets.with_generation_current(&b.environment_id, b.generation, || {
                                if let Some(prior) = preview {
                                    if prior.request != command || prior.expires <= Instant::now() {
                                        return None;
                                    }
                                    command["approval"] = json!(digest(&json!(confirm?)));
                                    let reserved = db.begin_release(owner, login, &task, &command).ok()?;
                                    pending = Some((reserved, command, false));
                                } else {
                                    if db.current(owner, &task.task_id).ok()?? != task
                                        || db.by_request(owner, &input.request_id).ok()?.is_some()
                                    {
                                        return None;
                                    }
                                    let key = self.preview_release(login, &task, command)?;
                                    view = json!({
                                        "status":"ready","bytes":reply.bytes,"pull":delivery["pull"],"sha":delivery["sha"],
                                        "tree":intent.version.tree,"head":intent.version.head,"confirmation":key
                                    });
                                }
                                Some(())
                            })??;
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some((reserved, command, lookup)) = pending {
            let intent = serde_json::from_value::<ReleaseIntent>(command["intent"].clone()).ok()?;
            view = json!({"operation":intent.operation,"status":"unknown","bytes":command["bytes"],
                "pull":command["pull"],"sha":command["sha"],"tree":intent.version.tree,"head":intent.version.head});
            let action = if lookup {
                ReleaseAction::Lookup(intent)
            } else {
                ReleaseAction::Remove(intent)
            };
            if reserved.phase == Phase::Terminated {
                view["status"] = json!("removed")
            } else if reserved.phase == Phase::Unknown
                && let Some(generation) = generation
                && let Some(reply) = state.targets.release_worktree(probe(action)?).await
                && matches!(reply.status, ReleaseStatus::Removed)
                && state
                    .targets
                    .with_generation_current(&b.environment_id, generation, || {
                        db.finish_release(owner, login, &reserved, &command).is_ok()
                    })
                    == Some(true)
            {
                view["status"] = json!("removed")
            }
        } else if confirm.is_some() {
            return None;
        }
        if !state
            .store
            .is_login_session_valid(login, auth::now_unix_secs())
            .ok()?
        {
            return None;
        }
        db.check_root(owner, &bound).ok()?;
        response["release"] = view;
        Some(Json(response).into_response())
    }
}
