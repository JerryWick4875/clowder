//! Discover the current reservation from the registered worktree, never from a client path.
use super::*;
use crate::db::development::{ClaimEffect, Next, Step};

impl Trial {
    pub(super) async fn overview(
        &self,
        state: &AppState,
        p: &WorktreePermit,
        login: i64,
        input: &Input,
    ) -> Response {
        let unverified = || error_response(StatusCode::CONFLICT, "unverified");
        let owner = self.registration.account_id;
        let tasks = state.store.development_tasks();
        let mut response = json!({
            "request_id": input.request_id, "repo": input.repo, "revision": input.revision, "task": null,
        });
        let task = match tasks.for_worktree(owner, p.directories[1]) {
            Ok(Some(task)) => task,
            Ok(None) => return Json(response).into_response(),
            Err(_) => return unverified(),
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
            return unverified();
        }

        let Ok(step) = tasks.overview_step(owner, &task) else {
            return unverified();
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
            return unverified();
        }
        let review = !claim_ok
            || task.phase == Phase::Unknown
            || b.authority_revision != self.authority
            || !state
                .targets
                .is_generation_current(&b.environment_id, b.generation);
        let Ok(queued) = tasks.resource_waiting(owner, &task.request_id) else {
            return unverified();
        };
        let next = match task.next() {
            Some(Next::Executor) if queued => "server",
            Some(Next::User) => "user",
            Some(Next::Executor) => "executor",
            Some(Next::Server) => "server",
            None => return unverified(),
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
            Phase::Terminated => return unverified(),
        };
        response["task"] = json!({
            "number": ticket.number, "step": step, "phase": phase,
            "next": next, "needs_review": review,
            "session_id": b.session_id, "environment_id": b.environment_id,
            "instance_id": b.instance_id, "system_account": b.system_account,
            "generation": b.generation, "directory": b.directory, "branch": b.branch,
            "head": b.head, "tree": b.tree,
        });
        Json(response).into_response()
    }
}
