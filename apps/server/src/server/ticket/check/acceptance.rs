//! Three separately attributed writes for the exact ticket in a confirmed Ready receipt.
use super::*;

// Evidence publication assigns AC numbers by position. Require the same
// numbering here, and preserve every byte outside the reviewed checkboxes.
fn checked_body(body: &str, proof: &Value) -> Option<String> {
    let criteria = proof["criteria"].as_array()?;
    let results = proof["results"].as_array()?;
    if criteria.len() != results.len() || results.iter().any(|result| result != "PASS") {
        return None;
    }
    rewrite(body, criteria, false)
}

pub(super) fn rewrite(body: &str, criteria: &[Value], reverse: bool) -> Option<String> {
    let mut result = String::new();
    let mut found = false;
    let mut section = false;
    let mut count = 0;
    for line in body.split_inclusive('\n') {
        let text = line.trim();
        if text.starts_with("## ") {
            section = text == "## 验收标准";
            if section && found {
                return None;
            }
            found |= section;
        } else if section && !text.is_empty() {
            let original = criteria.get(count)?.as_str()?;
            count += 1;
            let prefix = format!("- [ ] AC{count:02} ");
            let expected = if reverse { "- [x]" } else { "- [ ]" };
            if !original.starts_with(&prefix)
                || original.len() == prefix.len()
                || line.trim_end().strip_prefix(expected)? != &original[5..]
            {
                return None;
            }
            result.push_str(if reverse { "- [ ]" } else { "- [x]" });
            result.push_str(&line[5..]);
            continue;
        }
        result.push_str(line);
    }
    (count > 0 && count == criteria.len()).then_some(result)
}

pub(super) fn verify_comment(command: &Value, receipt: &Value, comments: &Value) -> Option<u64> {
    verify_issue_comment(
        command,
        receipt,
        comments,
        &command["ready"]["verdict"],
        &command["plan"]["comment"],
    )
}

pub(super) fn verify_issue_comment(
    command: &Value,
    receipt: &Value,
    comments: &Value,
    verdict: &Value,
    comment: &Value,
) -> Option<u64> {
    let target = &verdict["target"];
    let id = receipt["comment_id"]
        .as_u64()
        .filter(|id| (1..=9_007_199_254_740_991).contains(id))?;
    let url = format!(
        "https://api.github.com/repos/{}/issues/{}",
        target["repo"].as_str()?,
        target["number"].as_u64()?
    );
    let mut found = comments
        .as_array()?
        .iter()
        .filter(|item| item["id"] == id || item["body"] == *comment);
    let item = found.next()?;
    (found.next().is_none()
        && receipt == &json!({"command":command,"comment_id":id})
        && item["id"] == id
        && item["issue_url"] == url
        && item["user"]["id"] == verdict["actor_id"]
        && item["user"]["login"] == verdict["actor"]
        && item["body"] == *comment)
        .then_some(id)
}

const ACTIONS: [&str; 3] = ["comment", "check", "release"];

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    pub(super) ready: String,
    pub(super) approved: Option<Vec<String>>,
}

// A valid ticket can be larger than the entire confirmation request budget.
// Bind each compact ID to this one-shot preview and the reviewed evidence.
pub(super) fn approval_ids(confirmation: &str, rows: &[Value]) -> Vec<String> {
    rows.iter()
        .enumerate()
        .map(|(index, row)| binding::digest(&json!([confirmation, index, row])))
        .collect()
}

pub(super) fn show(view: &mut Value, steps: &[Value], status: &str) {
    let progress = steps
        .iter()
        .map(|step| {
            json!({"action":step["command"]["action"],"operation":step["command"]["operation"],
        "confirmed":status!="unknown" || step["comment_id"].is_number()})
        })
        .collect::<Vec<_>>();
    view["acceptance"] = json!({"status":status,"steps":progress});
}

impl Trial {
    // Only historical Ready verification can supply steps. The ordinary
    // claim check continues to require the original in-progress ticket.
    pub(in crate::server::ticket) async fn original_ticket(
        &self,
        steps: &[Value],
        preview: &mut Preview,
        comments: &Value,
    ) -> Option<u64> {
        if !self.registration.claim_sandbox.as_ref()?.ticket_acceptance {
            return None;
        }
        let first = &steps.first()?["command"];
        let plan = &first["plan"];
        let mut previous = Vec::new();
        let mut comment = None;
        for (index, step) in steps.iter().enumerate() {
            let command = &step["command"];
            let operation = command["operation"].as_str()?;
            if command["action"] != *ACTIONS.get(index)?
                || command["plan"] != *plan
                || command["ready"] != first["ready"]
                || command["previous"] != json!(previous)
            {
                return None;
            }
            let receipt = self.get(format!("acceptance/{operation}")).await?;
            let id = verify_comment(command, &receipt, comments)?;
            if comment.is_some_and(|prior| prior != id)
                || (!step["comment_id"].is_null() && receipt != *step)
            {
                return None;
            }
            comment = Some(id);
            previous.push(operation);
        }
        restore_accepted(first, steps.len(), preview)?;
        comment
    }
}

pub(super) fn restore_accepted(first: &Value, count: usize, preview: &mut Preview) -> Option<()> {
    let plan = &first["plan"];
    if count >= 2 {
        if preview.body_digest != plan["after"] {
            return None;
        }
        preview.body = rewrite(&preview.body, plan["criteria"].as_array()?, true)?;
        preview.body_digest = binding::digest(&json!(preview.body));
        preview.ticket["acceptance"] = plan["criteria"].clone();
    }
    if count == 3 {
        let ticket = &mut preview.ticket;
        if ticket["reasons"] != json!(["assigned", "missing_ready_label", "claim_found"])
            || ticket["labels"]
                .as_array()?
                .iter()
                .any(|l| l == "in-progress")
        {
            return None;
        }
        let labels = ticket["labels"].as_array_mut()?;
        labels.push(json!("in-progress"));
        labels.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        ticket["reasons"]
            .as_array_mut()?
            .insert(2, json!("conflicting_labels"));
    }
    if preview.body_digest != plan["before"]
        || first["ready"]["verdict"]["ticket_digest"] != preview.proof_digest()
    {
        return None;
    }
    Some(())
}

pub(super) fn acceptance_comment(
    verdict: &Value,
    head: &str,
    proof: &Value,
) -> Option<(String, Vec<Value>)> {
    use std::fmt::Write;
    let mut comment = format!(
        "## 本票验收\n\n[PR]({}) · [验收报告]({})\n\n候选 `{}`\n\n",
        verdict["pull"]["url"].as_str()?,
        verdict["comment"]["url"].as_str()?,
        head
    );
    let mut rows = vec![];
    for (index, criterion) in proof["criteria"].as_array()?.iter().enumerate() {
        let item = &proof["draft"]["items"][index];
        let actual = item["actual"].as_str()?;
        let evidence = item["evidence"].as_str()?;
        writeln!(comment, "- AC{:02} PASS · {actual} · {evidence}", index + 1).ok()?;
        rows.push(json!({"criterion":criterion,"actual":actual,"evidence":evidence}));
    }
    Some((comment, rows))
}

impl verdict::Round<'_> {
    fn acceptance_plan(&self, ready: &Value, ticket: &Preview) -> Option<(Value, Vec<Value>)> {
        let owner = self.trial.registration.account_id;
        let db = self.state.store.development_tasks();
        let verdict = &ready["verdict"];
        let check = db
            .by_request(owner, verdict["check_request"].as_str()?)
            .ok()??;
        let (saved, proof) = db.proof(owner, &check).ok()??;
        let published = db.publication(owner, self.task, None).ok()??;
        let (body, files) = proof::publication(
            &self.permit.repo,
            &proof,
            verdict["publication"].as_str()?,
            &saved,
        )?;
        if saved != verdict["proof_request"]
            || proof["complete"] != true
            || proof["digest"] != ticket.proof_digest()
            || proof["criteria"] != ticket.ticket["acceptance"]
            || published.publication["body"] != body
            || published.publication["files"] != json!(files)
        {
            return None;
        }
        let after = checked_body(&ticket.body, &proof)?;
        let (comment, rows) = acceptance_comment(verdict, &self.task.target.binding.head, &proof)?;
        Some((
            json!({"comment":comment,"criteria":proof["criteria"],"before":ticket.body_digest,
            "after":binding::digest(&json!(after))}),
            rows,
        ))
    }

    pub(super) async fn accept(
        &self,
        input: &super::Input,
        mut view: Value,
        ready: &Value,
        accept: &Input,
        current: impl Fn() -> bool,
    ) -> Option<Value> {
        let t = self.trial;
        let task = self.task;
        let owner = t.registration.account_id;
        let db = self.state.store.development_tasks();
        let target = t.registration.review_v1.as_ref()?;
        let b = &task.target.binding;
        let preview = if let Some(key) = &input.confirmation {
            Some(t.drafts.lock().ok()?.remove(key)?)
        } else {
            None
        };
        let mut steps = db.acceptance(owner, task).ok()?;
        if t.authority != b.authority_revision
            || steps.len() >= 3
            || db.by_request(owner, &input.request_id).ok()?.is_some()
        {
            return None;
        }
        let (ticket, _) = self.verified_ready(ready, b.generation, &steps).await?;
        let (plan, mut rows) = self.acceptance_plan(ready, &ticket)?;
        if steps.first().is_some_and(|s| s["command"]["plan"] != plan)
            || (steps.is_empty() && !ticket.can_comment)
        {
            return None;
        }
        if steps.is_empty() {
            let target = &ready["verdict"]["target"];
            let comments = t
                .get(format!(
                    "repos/{}/issues/{}/comments?per_page=100",
                    target["repo"].as_str()?,
                    target["number"].as_u64()?
                ))
                .await?;
            if comments.as_array()?.len() >= 99
                || comments
                    .as_array()?
                    .iter()
                    .any(|item| item["body"] == plan["comment"])
            {
                return None;
            }
        }
        let mut previous: Vec<Value> = steps
            .iter()
            .map(|s| s["command"]["operation"].clone())
            .collect();
        let mut command = json!({"operation":input.request_id,"action":ACTIONS[steps.len()],"ready":ready,"plan":plan,"previous":previous});
        let Some(preview) = preview else {
            return self.state.targets.with_generation_gate(|| {
                if !current() || db.acceptance(owner, task).ok()? != steps {
                    return None;
                }
                db.check_ready_verdict(owner, self.login, task, target, ready)
                    .ok()?;
                ready::show(&mut view, ready, "ready");
                show(&mut view, &steps, "preview");
                view["acceptance"]["operation"] = json!(input.request_id);
                let key = t.preview_draft_action(self.login, task, command)?;
                let ids = approval_ids(&key, &rows);
                for (row, id) in rows.iter_mut().zip(ids) {
                    row["id"] = json!(id);
                }
                view["acceptance"]["rows"] = Value::Array(rows);
                view["acceptance"]["comment"] = plan["comment"].clone();
                view["confirmation"] = json!(key);
                Some(view)
            });
        };
        if preview.command != command
            || preview.login != self.login
            || preview.task != *task
            || accept.approved.as_deref()? != approval_ids(input.confirmation.as_deref()?, &rows)
        {
            return None;
        }
        let mut lookup = true;
        loop {
            let reserved = self.state.targets.with_generation_gate(|| {
                if !current() || preview.expires <= Instant::now() {
                    return false;
                }
                db.reserve_review_write(owner, self.login, task, target, &command)
                    .is_ok()
            });
            if !reserved {
                if command == preview.command {
                    return None;
                }
                break;
            }
            let reply = Trial::read_json(
                t.client
                    .post("http://trial.invalid/acceptance")
                    .json(&command),
            )
            .await;
            steps.push(json!({"command":command,"comment_id":null}));
            let observed = self.verified_ready(ready, b.generation, &steps).await;
            let Some((_, Some(id))) = observed else {
                lookup = false;
                break;
            };
            if reply != Some(json!({"command":command,"comment_id":id}))
                || !self.state.targets.with_generation_gate(|| {
                    current()
                        && db
                            .confirm_review_effect(
                                owner,
                                self.login,
                                task,
                                target,
                                &command,
                                Some(&json!(id)),
                            )
                            .is_ok()
                })
            {
                lookup = false;
                break;
            }
            steps.last_mut()?["comment_id"] = json!(id);
            if steps.len() == 3
                || self
                    .verified_ready(ready, b.generation, &steps)
                    .await
                    .is_none()
            {
                break;
            }
            previous.push(command["operation"].clone());
            command["operation"] = json!(auth::generate_token());
            command["action"] = json!(ACTIONS[steps.len()]);
            command["previous"] = json!(previous);
        }
        let mut view = self.observe_ready(view, ready, lookup).await?;
        view["acceptance"]["operation"] = json!(input.request_id);
        Some(view)
    }
}

#[test]
fn ticket_acceptance_only_ticks_the_original_passing_rows_in_the_ac_section() {
    let body = "- [ ] AC01 other\r\n## 验收标准\r\n- [ ] AC01 first\r\n- [ ] AC02 next\r\n## 备注\r\n- [ ] AC02 next";
    let proof =
        json!({"criteria":["- [ ] AC01 first", "- [ ] AC02 next"],"results":["PASS","PASS"]});
    assert_eq!(
        checked_body(body, &proof).as_deref(),
        Some(
            "- [ ] AC01 other\r\n## 验收标准\r\n- [x] AC01 first\r\n- [x] AC02 next\r\n## 备注\r\n- [ ] AC02 next"
        )
    );
    for stale in [
        body.replace("first", "changed"),
        body.replace(" AC02 next", " AC01 first"),
        body.replace("[ ]", "[x]"),
        format!("{body}\n## 验收标准\n- [ ] AC03"),
    ] {
        assert!(checked_body(&stale, &proof).is_none());
    }
    let mut failed = proof;
    failed["results"][1] = json!("BLOCKED");
    assert!(checked_body(body, &failed).is_none());
}

#[test]
fn ticket_acceptance_requires_exact_ledger_and_actual_unique_comment() {
    let command = json!({"operation":"first","action":"comment","plan":{"comment":"AC01 PASS"},
        "ready":{"verdict":{"target":{"repo":"demo/client","number":42},"actor":"worker","actor_id":17}}});
    let receipt = json!({"command":command,"comment_id":320});
    let item = json!({"id":320,"user":{"login":"worker","id":17},"body":"AC01 PASS",
        "issue_url":"https://api.github.com/repos/demo/client/issues/42"});
    let verify = |receipt: &Value, comments: Value| verify_comment(&command, receipt, &comments);
    assert_eq!(verify(&receipt, json!([item])), Some(320));
    assert!(verify(&receipt, json!([item, item])).is_none());
    let mut wrong = receipt.clone();
    wrong["command"]["operation"] = json!("unrelated");
    assert!(verify(&wrong, json!([item])).is_none());
    for key in ["id", "user", "issue_url", "body"] {
        let mut other = item.clone();
        other[key] = Value::Null;
        assert!(verify(&receipt, json!([other])).is_none());
    }
}
