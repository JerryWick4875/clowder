//! Discover the current reservation from the registered worktree, never from a client path.
use super::*;
use crate::db::development::{ClaimEffect, Next, Step};

impl Trial {
    pub(super) async fn overview(
        &self,
        state: &AppState,
        login: i64,
        input: &Input,
    ) -> Option<Value> {
        let mut response = json!({
            "request_id": input.request_id, "repo": input.repo, "revision": input.revision,
        });
        if input.action == Action::Overview {
            response["task"] = self.task_view(state, login, false).await?;
        } else {
            let tasks = state.store.development_tasks();
            let owner = self.registration.account_id;
            let repo = self.registration.binding.as_ref()?.repo_id;
            let before = tasks.oversight_state(owner, repo).ok()?;
            let mut rows = vec![];
            for trial in std::iter::once(self).chain(self.other.as_deref()) {
                let row = trial.task_view(state, login, true).await?;
                if !row.is_null() {
                    rows.push(row);
                }
            }
            if tasks.oversight_state(owner, repo).ok()? != before {
                return None;
            }
            response["tasks"] = json!(rows);
        }
        state
            .store
            .is_login_session_valid(login, auth::now_unix_secs())
            .ok()?
            .then_some(response)
    }

    async fn task_view(&self, state: &AppState, login: i64, details: bool) -> Option<Value> {
        let p = self.registration.binding.as_ref()?;
        let owner = self.registration.account_id;
        let tasks = state.store.development_tasks();
        let Some(task) = tasks.for_worktree(owner, p.directories[1]).ok()? else {
            return Some(Value::Null);
        };
        let b = &task.target.binding;
        let ticket = &task.target.ticket;
        if ticket.host != "github.com"
            || ticket.repository_id != p.repo_id
            || b.session_id != p.session_id
            || b.environment_id != p.environment_id
            || b.instance_id != p.instance_id
            || b.system_account != p.system_account
            || b.directory != p.directory
            || b.git_dir != p.directories[2]
            || b.common_dir != p.directories[3]
            || b.branch != p.branch
            || tasks.check_root(owner, p).is_err()
        {
            return None;
        }

        let Ok(step) = tasks.overview_step(owner, &task) else {
            return None;
        };
        // Intermediate receipts never prove a completed claim. Do not contact
        // a real repository when querying a saved sandbox reservation.
        let claim_ok = match task.step {
            Step::Claim(ClaimEffect::Comment)
                if task.phase == Phase::Confirmed
                    || matches!(step, Step::Check | Step::Commit | Step::Push) =>
            {
                matches!(
                    tokio::time::timeout(Duration::from_secs(20), self.readback(&task)).await,
                    Ok(Some(_))
                )
            }
            Step::Deliver if task.claim.is_some() => false,
            Step::Claim(_) => false,
            _ => true,
        };
        if tasks.current(owner, &task.task_id).ok().flatten().as_ref() != Some(&task)
            || tasks.check_root(owner, p).is_err()
            || !matches!(
                state
                    .store
                    .is_login_session_valid(login, auth::now_unix_secs()),
                Ok(true)
            )
        {
            return None;
        }
        let review = !claim_ok
            || task.phase == Phase::Unknown
            || b.authority_revision != self.authority
            || !state
                .targets
                .is_generation_current(&b.environment_id, b.generation);
        let Ok(queued) = tasks.resource_waiting(owner, &task.request_id) else {
            return None;
        };
        let next = match task.next() {
            Some(Next::Executor) if queued => "server",
            Some(Next::User) => "user",
            Some(Next::Executor) => "executor",
            Some(Next::Server) => "server",
            None => return None,
        };
        let step = match step {
            Step::Claim(_) => "claim",
            Step::Implement => "implement",
            Step::Check => "check",
            Step::Push => "push",
            Step::Commit => "commit",
            Step::Deliver => "deliver",
        };
        let phase = match task.phase {
            Phase::Waiting => "waiting",
            Phase::Sent if queued => "queued",
            Phase::Sent => "sent",
            Phase::Confirmed => "confirmed",
            Phase::Unknown => "unknown",
            Phase::Terminated => return None,
        };
        let mut row = json!({
            "number": ticket.number, "step": step, "phase": phase,
            "next": next, "needs_review": review,
            "session_id": b.session_id, "environment_id": b.environment_id,
            "instance_id": b.instance_id, "system_account": b.system_account,
            "generation": b.generation, "directory": b.directory, "branch": b.branch,
            "head": b.head, "tree": b.tree,
        });
        if details {
            if self
                .registration
                .claim_sandbox
                .as_ref()
                .is_some_and(|m| m.number != ticket.number || m.issue_id != ticket.ticket_id)
            {
                return None;
            }
            row["task_id"] = json!(task.task_id);
            row["attempt_id"] = json!(task.attempt_id);
            row["bound_request"] = json!(tasks.bound_request(owner, &task).ok()?);
            row["base"] = json!(b.base);
            row["request"] = json!(task.request_id);
            let stage = match phase {
                _ if review => "unknown",
                "queued" => "queued",
                "sent" => "running",
                _ => "action",
            };
            row["stage"] = json!(stage);
            self.locators(state, login, &task, &mut row)?;
            if tasks.current(owner, &task.task_id).ok()?? != task
                || tasks.check_root(owner, p).is_err()
            {
                return None;
            }
        }
        Some(row)
    }

    // Return version locators only. A draft records creation, even when a
    // later push has moved the branch. Only its original endpoint verifies it.
    fn locators(
        &self,
        state: &AppState,
        login: i64,
        task: &DevelopmentTask,
        row: &mut Value,
    ) -> Option<()> {
        let owner = self.registration.account_id;
        let tasks = state.store.development_tasks();
        let mut versions = vec![];
        if self.registration.check_recipe.is_some() {
            let (checks, resource) = tasks.check_snapshot(owner, task).ok()?;
            row["resource"] = resource;
            for check in checks {
                versions.push(json!({"kind":"check","request":check.request_id,"head":check.head,"tree":check.tree}));
            }
        }
        if self.registration.candidate_push_v1.is_some()
            && (row["step"] == "push" || self.registration.check_recipe.is_none())
        {
            row["resource"] = tasks.push_snapshot(owner, task).ok()?.1;
        }
        if let Some(target) = &self.registration.review_v1
            && task.claim.is_some()
        {
            let (review, resource) = tasks
                .review_snapshot(owner, login, task, target, None)
                .ok()?;
            if let Some(review) = review {
                let probe = &review["request"]["probe"];
                if probe["target"] != json!(target) {
                    return None;
                }
                let version = &probe["version"];
                let interrupted = review["outcome"] == "interrupted" && review["ended"].is_number();
                versions.push(
                    json!({"kind":"review","interrupted":interrupted,"request":review["operation"],"round":review["round"],
                    "check":review["check"],"head":version["head"],"tree":version["tree"]}),
                );
                if !interrupted && !review["answer"].is_string() {
                    let latest = &resource["latest"];
                    row["stage"] = json!(if row["needs_review"] == true
                        || latest["request_id"] != review["operation"]
                        || latest["ended"] != false
                        || resource["holder"]["uncertain"] == true
                    {
                        "unknown"
                    } else if latest["elapsed_ms"].is_null() {
                        "queued"
                    } else {
                        "running"
                    });
                    row["resource"] = resource;
                    row["step"] = json!("review");
                    row["request"] = review["operation"].clone();
                }
            }
            if self.registration.claim_sandbox.as_ref()?.review_verdict {
                for edit in tasks.verdict_history(owner, task).ok()? {
                    let version = &edit["target"];
                    if edit["source"]["target"] == json!(target)
                        && version["head"] != task.target.binding.head
                    {
                        versions.push(json!({"kind":"review","request":edit["review"],"round":edit["round"],
                            "check":edit["check_request"],"head":version["head"],"tree":version["tree"]}));
                    }
                }
            }
        }
        if self
            .registration
            .claim_sandbox
            .as_ref()
            .is_some_and(|s| s.draft_pr)
            && let Some(draft) = tasks.draft(owner, task).ok()?
        {
            let version = &draft.intent["target"];
            versions.push(json!({"kind":"draft","request":draft.request_id,
                "pull":draft.report.map(|value| value["number"].clone()),"head":version["head"],"tree":version["tree"]}));
        }
        let pending = tasks.pending_effects(owner, task).ok()?;
        if !pending.is_empty() {
            row["stage"] = json!("unknown");
            row["needs_review"] = json!(true);
            row["pending"] = json!(pending);
        }
        row["versions"] = json!(versions);
        Some(())
    }
}
