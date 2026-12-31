//! One conditional handoff in the credential-free single-ticket publisher.
use super::*;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    bound_request: String,
    claim_request: String,
    original: Option<String>,
    done: Option<String>,
    left: Option<String>,
    blockers: Option<String>,
    approved: Option<Value>,
}

fn changes(command: &Value) -> Value {
    json!({"unassign":command["actor"],"remove":"in-progress","add":"ready-for-agent","comment":command["comment"]})
}

impl Trial {
    async fn handoff_plan(
        &self,
        state: &AppState,
        task: &DevelopmentTask,
        p: &WorktreePermit,
        operation: &str,
        form: &Input,
    ) -> Option<Value> {
        let b = &task.target.binding;
        let t = &task.target.ticket;
        let owner = self.registration.account_id;
        let db = state.store.development_tasks();
        let done = form.done.as_deref()?;
        let left = form.left.as_deref()?;
        let blockers = form.blockers.as_deref()?;
        if ![done, left, blockers]
            .into_iter()
            .all(binding::report::safe_summary)
            || b.head == b.base
            || clowder_github::contains_secret(&b.branch)
            || db.draft(owner, task).ok()?.is_some()
        {
            return None;
        }
        let (claim, preview) = self.claim_readback(task).await?;
        if !preview.can_comment || preview.ticket["parent"]["state"] != "open" {
            return None;
        }
        let check = match db.checks(owner, task).ok()?.pop() {
            None => "just check 未运行".to_string(),
            Some(entry) => {
                let scope =
                    if entry.head == b.head && entry.tree == b.tree && entry.manifest == b.manifest
                    {
                        "本次候选"
                    } else {
                        "其他版本"
                    };
                let result = match entry.report {
                    Some(report) if report.valid() => {
                        use clowder_protocol::CheckResult;
                        let status = match report.result {
                            CheckResult::NotRun => "未运行",
                            CheckResult::Changed => "输入变化",
                            CheckResult::Incomplete => "未完成",
                            CheckResult::Finished => "已结束",
                            CheckResult::Unknown => "待核对",
                        };
                        match report.exit_code {
                            Some(code) => format!("{status} 退出码 {code}"),
                            None => status.to_owned(),
                        }
                    }
                    _ => "待核对".to_owned(),
                };
                format!("just check {scope} {} {result}", entry.head)
            }
        };
        let comment = format!(
            "branch: {}\nhead: {}\ndone: {done}\nleft: {left}\nblockers: {blockers}\ncheck: {check}",
            b.branch, b.head
        );
        let comments = self
            .get(format!(
                "repos/{}/issues/{}/comments?per_page=100",
                p.repo, t.number
            ))
            .await?;
        let items = comments.as_array()?;
        if items.len() >= 99 || items.iter().any(|item| item["body"] == comment) {
            return None;
        }
        let pushes = self.verified_pushes(state, task, p, b.generation).await?;
        let push = &pushes.last()?.request_id;
        let mut command = json!({"operation":operation,"task_id":task.task_id,"attempt_id":task.attempt_id,
            "actor":claim["actor"],"actor_id":claim["actor_id"],"claim":claim,"push_request":push,
            "target":{"repo":p.repo,"repo_id":p.repo_id,"number":t.number,"issue_id":t.ticket_id,"branch":b.branch,"head":b.head,"tree":b.tree},
            "ticket_digest":preview.proof_digest(),"released":released_digest(&preview)?,"comment":comment});
        let approved = changes(&command);
        command
            .as_object_mut()?
            .extend(approved.as_object()?.clone());
        Some(command)
    }

    pub(super) async fn handoff(
        &self,
        state: &AppState,
        login: i64,
        input: &super::Input,
        task: &DevelopmentTask,
        p: &WorktreePermit,
        form: &Input,
    ) -> Option<Value> {
        let owner = self.registration.account_id;
        let db = state.store.development_tasks();
        let b = &task.target.binding;
        let claim = task.claim.as_ref()?;
        let sandbox = self.registration.claim_sandbox.as_ref()?;
        if !sandbox.handoff
            || sandbox.actor != claim.actor
            || sandbox.actor_id != claim.actor_id
            || sandbox.number != input.number
            || sandbox.issue_id != task.target.ticket.ticket_id
            || input.repo != claim.repo
            || form.bound_request != claim.bound_request
            || form.claim_request != claim.request_id
            || (input.action == Action::Confirm) != form.approved.is_some()
        {
            return None;
        }
        let mut view = json!({"request_id":input.request_id,"repo":input.repo,"number":input.number,"revision":input.revision,
            "task_id":task.task_id,"bound_request":claim.bound_request,"claim_request":claim.request_id,
            "actor":claim.actor,"base":b.base,"branch":b.branch,"head":b.head});
        let (record, reply) = if input.action == Action::History {
            if form.done.is_some() || form.left.is_some() || form.blockers.is_some() {
                return None;
            }
            if db.handoff(owner, task).ok()?.is_none() && form.original.is_none() {
                view["empty"] = json!(true);
                return Some(view);
            }
            (task.clone(), None)
        } else {
            if !task.check_ready()
                || form.original.is_some()
                || b.authority_revision != self.authority
                || db.by_request(owner, &input.request_id).ok()?.is_some()
            {
                return None;
            }
            let pending = if let Some(key) = &input.confirmation {
                Some(self.drafts.lock().ok()?.remove(key)?)
            } else {
                None
            };
            let command = self
                .handoff_plan(state, task, p, &input.request_id, form)
                .await?;
            let Some(preview) = pending else {
                if !db.can_preview_handoff(owner, task).ok()?
                    || !state
                        .targets
                        .is_generation_current(&p.environment_id, b.generation)
                {
                    return None;
                }
                view["original"] = json!(input.request_id);
                view["comment"] = command["comment"].clone();
                view["confirmation"] = json!(self.preview_draft_action(login, task, command)?);
                return Some(view);
            };
            if preview.task != *task
                || preview.login != login
                || preview.command != command
                || form.approved.as_ref()? != &changes(&command)
            {
                return None;
            }
            let record = state.targets.with_generation_current(
                &p.environment_id,
                b.generation,
                || {
                    if preview.expires <= Instant::now() {
                        return None;
                    }
                    db.begin_handoff(owner, login, task, &command).ok()
                },
            )??;
            let reply = Self::read_json(
                self.client
                    .post("http://trial.invalid/handoffs")
                    .json(&command),
            )
            .await;
            (record, Some(reply.unwrap_or(Value::Null)))
        };
        let prior = db.handoff(owner, &record).ok()??;
        let command = &prior.intent;
        if prior.request_id != record.request_id
            || form
                .original
                .as_ref()
                .is_some_and(|id| *id != prior.request_id)
        {
            return None;
        }
        view["original"] = json!(prior.request_id);
        view["comment"] = command["comment"].clone();
        let observed = async {
            let receipt = self.get(format!("handoffs/{}", prior.request_id)).await;
            let ticket = self
                .registration
                .preview(input.number as u64, |path| self.get(path))
                .await?;
            view["labels"] = ticket.ticket["labels"].clone();
            view["assignees"] = ticket.ticket["assignees"].clone();
            let comments = self
                .get(format!(
                    "repos/{}/issues/{}/comments?per_page=100",
                    p.repo, input.number
                ))
                .await?;
            let receipt = receipt?;
            let id = verified(command, &ticket, &receipt, &comments, &mut view)?;
            let generation = state.presence.current_generation(&p.environment_id)?;
            if reply.is_some_and(|r| r != receipt || generation != b.generation)
                || self
                    .get(format!(
                        "claims/{}",
                        command["claim"]["operation"].as_str()?
                    ))
                    .await?
                    != command["claim"]
                || self
                    .verified_pushes(state, &record, p, generation)
                    .await?
                    .last()?
                    .request_id
                    != command["push_request"]
            {
                return None;
            }
            state
                .targets
                .with_generation_current(&p.environment_id, generation, || {
                    if let Some(saved) = prior.report {
                        (saved == id && db.current(owner, &record.task_id).ok()?? == record)
                            .then_some(())
                    } else {
                        db.confirm_handoff(owner, login, &record, id).ok()
                    }
                })?
        }
        .await;
        db.check_root(owner, p).ok()?;
        view["verified"] = json!(observed.is_some());
        Some(view)
    }
}
// Derive the exact post-write projection, keeping the original claim visible.
// A ready label does not make a ticket with claim history a fresh candidate.
fn released_digest(ticket: &Preview) -> Option<String> {
    let mut after = ticket.ticket.clone();
    let labels = after["labels"].as_array_mut()?;
    let slot = labels.iter_mut().find(|label| **label == "in-progress")?;
    *slot = json!("ready-for-agent");
    labels.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    after["assignees"] = json!([]);
    after["assignee_ids"] = json!([]);
    after["reasons"] = json!(["claim_found"]);
    Some(binding::digest(&json!([after, ticket.body_digest])))
}

fn verified(
    command: &Value,
    ticket: &Preview,
    receipt: &Value,
    comments: &Value,
    view: &mut Value,
) -> Option<u64> {
    let id =
        acceptance::verify_issue_comment(command, receipt, comments, command, &command["comment"])?;
    view["comment_id"] = json!(id);
    let claim = &command["claim"];
    let items = comments.as_array()?;
    let original = items
        .iter()
        .find(|item| item["id"] == claim["comment_id"])?;
    if items.len() >= 100
        || original["user"]["login"] != claim["actor"]
        || original["user"]["id"] != claim["actor_id"]
        || original["body"] != claim["value"]
        || command["released"] != ticket.proof_digest()
    {
        return None;
    }
    Some(id)
}

#[test]
fn handoff_needs_the_original_ledger_comment_and_exact_released_ticket() {
    let mut ticket = Preview {
        ticket: json!({"labels":["difficulty:high","in-progress","type:ticket"],
        "assignees":["worker"],"assignee_ids":[17],"latest_claim":{"id":7},
        "reasons":["assigned","missing_ready_label","conflicting_labels","claim_found"]}),
        body: String::new(),
        body_digest: "body".into(),
        parent_sections: vec![],
        can_comment: true,
    };
    let command = json!({"operation":"request","actor":"worker","actor_id":17,
        "target":{"repo":"demo/client","number":42},"comment":"branch: feat/42",
        "claim":{"comment_id":7,"actor":"worker","actor_id":17,"value":"agent: worker"},
        "released":released_digest(&ticket).unwrap()});
    let receipt = json!({"command":command,"comment_id":135});
    let item = json!({"id":135,"body":"branch: feat/42","user":{"login":"worker","id":17},
        "issue_url":"https://api.github.com/repos/demo/client/issues/42"});
    let original = json!({"id":7,"user":item["user"],"body":"agent: worker"});
    let comments = json!([original, item]);
    let verify = |t: &Preview, r: &Value, c: &Value| verified(&command, t, r, c, &mut json!({}));
    assert_eq!(verify(&ticket, &receipt, &comments), None);
    ticket.ticket["labels"] = json!(["difficulty:high", "ready-for-agent", "type:ticket"]);
    ticket.ticket["reasons"] = json!(["claim_found"]);
    ticket.ticket["assignees"] = json!([]);
    ticket.ticket["assignee_ids"] = json!([]);
    assert_eq!(verify(&ticket, &receipt, &comments), Some(135));
    assert_eq!(verify(&ticket, &json!({"comment_id":135}), &comments), None);
    assert_eq!(
        verify(&ticket, &receipt, &json!([original, item, item])),
        None
    );
    ticket.body_digest = "other".into();
    assert_eq!(verify(&ticket, &receipt, &comments), None);
}
