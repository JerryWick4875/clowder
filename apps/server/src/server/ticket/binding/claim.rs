//! One confirmed plan, four separately recorded sandbox effects. Never retry a write.
use super::*;
use crate::db::development::{
    ClaimEffect::{self, *},
    Outcome, Step,
};

pub(super) fn matches(
    plan: &Claim,
    effect: ClaimEffect,
    mut ticket: Value,
    comments: &Value,
) -> bool {
    if ticket["assignees"] != json!([plan.actor])
        || ticket["assignee_ids"] != json!([plan.actor_id])
    {
        return false;
    }
    // Undo only the expected projection changes, then compare the whole preview.
    let mut reasons = vec!["assigned"];
    let Some(labels) = ticket["labels"].as_array_mut() else {
        return false;
    };
    if matches!(effect, RemoveReady | Comment) {
        labels.push(json!("ready-for-agent"));
        reasons.push("missing_ready_label");
    }
    if effect != Assign {
        let Some(i) = labels.iter().position(|l| l == "in-progress") else {
            return false;
        };
        labels.remove(i);
        reasons.push("conflicting_labels");
    }
    labels.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    if effect == Comment {
        reasons.push("claim_found");
        let Some(items) = comments.as_array() else {
            return false;
        };
        let mut claims = items.iter().filter(|c| {
            c["body"].as_str().is_some_and(|text| {
                text.lines()
                    .any(|line| line.trim_start().to_ascii_lowercase().starts_with("agent:"))
            })
        });
        let Some(item) = claims.next() else {
            return false;
        };
        if claims.next().is_some()
            || item["user"]["login"] != plan.actor
            || item["user"]["id"] != plan.actor_id
            || item["body"] != plan.comment
            || item["id"] != ticket["latest_claim"]["id"]
            || ticket["latest_claim"]["author"] != plan.actor
        {
            return false;
        }
        ticket["latest_claim"] = Value::Null;
    }
    if ticket["reasons"] != json!(reasons) {
        return false;
    }
    ticket["assignees"] = json!([]);
    ticket["assignee_ids"] = json!([]);
    ticket["candidate"] = json!(true);
    ticket["reasons"] = json!([]);
    digest(&ticket) == plan.digest
}

impl Trial {
    pub(super) fn command(
        &self,
        task: &DevelopmentTask,
        plan: &Claim,
        effect: ClaimEffect,
    ) -> Option<Value> {
        let mock = self.registration.claim_sandbox.as_ref()?;
        let t = &task.target.ticket;
        let allowed = if self.registration.batch_v1.is_some() {
            task.entry()?.claim == *plan
                && self
                    .registration
                    .task_worktree_v1
                    .as_ref()?
                    .target(t.repository_id, t.number)?
                    .0
                    == t.ticket_id
        } else {
            task.entry().is_none() && t.number == mock.number && t.ticket_id == mock.issue_id
        };
        if !allowed
            || t.repository_id as u64 != self.registration.repo_id
            || plan.actor != mock.actor
            || plan.actor_id != mock.actor_id
            || plan.repo != self.registration.repo
        {
            return None;
        }
        let value = match effect {
            Assign => &plan.actor,
            AddProgress => "in-progress",
            RemoveReady => "ready-for-agent",
            Comment => &plan.comment,
        };
        Some(
            json!({"operation":plan.operation(effect),"action":effect,"value":value,
            "repo":plan.repo,"repo_id":t.repository_id,"number":t.number,"issue_id":t.ticket_id,
            "actor":plan.actor,"actor_id":plan.actor_id,"task_id":task.task_id,"attempt_id":task.attempt_id}),
        )
    }

    pub(in crate::server::ticket) async fn readback(
        &self,
        task: &DevelopmentTask,
    ) -> Option<Value> {
        Some(self.claim_readback(task).await?.0)
    }

    pub(in crate::server::ticket) async fn claim_readback(
        &self,
        task: &DevelopmentTask,
    ) -> Option<(Value, Preview)> {
        let (command, preview, _) = self.claim_snapshot(task, &[]).await?;
        Some((command, preview))
    }

    pub(in crate::server::ticket) async fn claim_snapshot(
        &self,
        task: &DevelopmentTask,
        steps: &[Value],
    ) -> Option<(Value, Preview, Option<u64>)> {
        let plan = task.claim.as_ref()?;
        let Step::Claim(effect) = task.step else {
            return None;
        };
        let mut command = self.command(task, plan, effect)?;
        let receipt = self.get(format!("claims/{}", plan.operation(effect))).await;
        let mut preview = self
            .registration
            .preview(task.target.ticket.number as u64, |path| self.get(path))
            .await?;
        let ticket = &preview.ticket;
        if effect != Comment && !preview.can_comment {
            return None;
        }
        let comments = if effect == Comment {
            let id = ticket["latest_claim"]["id"].as_u64()?;
            if task
                .claim_receipt
                .as_ref()?
                .comment_id
                .is_some_and(|prior| prior != id)
            {
                return None;
            }
            command["comment_id"] = json!(id);
            self.get(format!(
                "repos/{}/issues/{}/comments?per_page=100",
                plan.repo, task.target.ticket.number
            ))
            .await?
        } else {
            Value::Null
        };
        let accepted = if steps.is_empty() {
            None
        } else {
            Some(self.original_ticket(steps, &mut preview, &comments).await?)
        };
        (receipt.as_ref() == Some(&command)
            && matches(plan, effect, preview.ticket.clone(), &comments))
        .then_some((command, preview, accepted))
    }

    pub(super) async fn claim_view(
        &self,
        state: &AppState,
        login: i64,
        input: &Input,
        task: &DevelopmentTask,
    ) -> Option<Response> {
        let plan = task.claim.as_ref()?;
        let effect = match task.step {
            Step::Claim(effect) => effect,
            Step::Deliver => Comment,
            _ => return None,
        };
        self.command(task, plan, effect)?;
        let verified = self.readback(task).await;
        if !state
            .store
            .is_login_session_valid(login, auth::now_unix_secs())
            .ok()?
        {
            return None;
        }
        let b = &task.target.binding;
        let review = verified.is_none()
            || effect != Comment
            || task.phase != Phase::Confirmed
            || b.authority_revision != self.authority
            || !state
                .targets
                .is_generation_current(&b.environment_id, b.generation);
        let mut response = input.view(b);
        response["task_id"] = json!(task.task_id);
        response["bound_request"] = json!(plan.bound_request);
        response["needs_review"] = json!(review);
        if effect == Comment && self.registration.claim_sandbox.as_ref()?.handoff {
            response["handoff"] = json!(true);
            if task.step == Step::Deliver {
                response["handoff_request"] = json!(task.request_id);
            }
        }
        if self.registration.candidate_commit_v1.is_some() {
            response["candidate_commit_v1"] = json!(true);
        }
        if self.registration.candidate_push_v1.is_some() {
            response["candidate_push_v1"] = json!(true);
        }
        if let Some(recipe) = &self.registration.check_recipe {
            response["check_recipe"] = json!(recipe);
        }
        if self.registration.review_delivery_v1.is_some() {
            response["attempt_id"] = json!(task.attempt_id);
        }
        response["claim_request"] = json!(plan.request_id);
        response["effect"] = json!(effect);
        response["actor"] = json!(plan.actor);
        response["comment"] = json!(plan.comment);
        response["verified"] = json!(verified.is_some());
        if effect == Comment && self.registration.claim_sandbox.as_ref()?.draft_pr {
            response["draft_pr"] = json!(true);
        }
        if effect == Comment && self.registration.claim_sandbox.as_ref()?.reports {
            response["reports"] = json!(true);
        }
        if let Some(id) = verified.and_then(|v| v["comment_id"].as_u64()) {
            response["comment_id"] = json!(id.to_string());
        }
        Some(Json(response).into_response())
    }

    pub(super) async fn publish(
        &self,
        state: &AppState,
        login: i64,
        input: &Input,
        confirmation: Confirmation,
    ) -> Option<Response> {
        let (task, plan) = confirmation.claim?;
        if input.approvals.as_ref()
            != Some(&json!({"actor":plan.actor,"add":"in-progress",
            "remove":"ready-for-agent","comment":plan.comment}))
        {
            return None;
        }
        let task = match self
            .publish_claim(state, login, task, &plan, confirmation.expires)
            .await?
        {
            Ok(t) => t,
            Err(r) => return Some(r),
        };
        self.claim_view(state, login, input, &task).await
    }

    pub(super) async fn publish_claim(
        &self,
        state: &AppState,
        login: i64,
        mut task: DevelopmentTask,
        plan: &Claim,
        expires: Instant,
    ) -> Option<Result<DevelopmentTask, Response>> {
        let owner = self.registration.account_id;
        let mut db = state.store.development_tasks();
        let b = task.target.binding.clone();
        for effect in [Assign, AddProgress, RemoveReady, Comment] {
            let command = self.command(&task, plan, effect)?;
            // The post-write read and the next pre-write read are independent.
            if effect == Assign {
                let Preview {
                    ticket,
                    can_comment,
                    ..
                } = self
                    .registration
                    .preview(task.target.ticket.number as u64, |path| self.get(path))
                    .await?;
                if !can_comment {
                    return comment_limit(state, login).map(Err);
                }
                if ticket["candidate"] != true || digest(&ticket) != plan.digest {
                    return None;
                }
            } else if self.readback(&task).await.is_none() {
                break;
            }
            self.verify_batch_claim(state, login, &task).await?;
            let saved = state.targets.with_generation_current(
                &b.environment_id,
                b.generation,
                || {
                    if Instant::now() >= expires {
                        return None;
                    }
                    db.claim(owner, login, &task, plan, effect).ok()
                },
            )??;
            if saved.replayed {
                return None;
            }
            let sent = saved.task;
            let reply = Self::read_json(
                self.client
                    .post("http://trial.invalid/claims")
                    .json(&command),
            )
            .await;
            let observed = self.readback(&sent).await;
            if reply != observed || observed.is_none() {
                task = db.settle(owner, &sent, Outcome::Unknown).ok()?;
                break;
            }
            let outcome = if effect == Comment {
                Outcome::Commented(observed?["comment_id"].as_u64()?)
            } else {
                Outcome::Succeeded
            };
            task = state.targets.with_generation_current(
                &b.environment_id,
                b.generation,
                || db.settle(owner, &sent, outcome).ok(),
            )??;
        }
        Some(Ok(task))
    }
}
