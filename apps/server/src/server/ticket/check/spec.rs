//! Parent acceptance is a separate operation after the confirmed ticket merge.
use super::*;
use std::collections::HashSet;
use std::fmt::Write;

// Only server-verified references go into the public comment. Never quote
// ticket text or accept a child's closure as evidence for a parent AC.
fn comment(criteria: &[Value], children: &[Value]) -> Option<String> {
    let mut result = String::from("## 父规格验收\n");
    let mut covered = HashSet::new();
    let mut pulls = HashSet::new();
    for child in children {
        let ac = child["ac"].as_u64()?;
        let number = child["number"].as_u64()?;
        if !(1..=criteria.len() as u64).contains(&ac) {
            return None;
        }
        if let Some(ids) = child["replacements"].as_array() {
            if ids.is_empty()
                || !ids.iter().all(|id| {
                    children.iter().any(|other| {
                        other["number"] == *id && other["ac"] == ac && other["delivery"].is_object()
                    })
                })
            {
                return None;
            }
            write!(
                result,
                "\n- #{number} [已拆分]({})，替代票",
                child["note"].as_str()?
            )
            .ok()?;
            for id in ids {
                write!(result, " #{}", id.as_u64()?).ok()?;
            }
            continue;
        }
        let delivery = &child["delivery"];
        let pull = delivery["pull"].as_str()?;
        if !pulls.insert(pull) {
            return None;
        }
        covered.insert(ac);
        write!(
            result,
            "\n- AC{ac:02} PASS · #{number} · [PR]({pull}) · [本票验收]({}) · [验收报告]({})",
            delivery["acceptance"].as_str()?,
            delivery["report"].as_str()?
        )
        .ok()?;
    }
    (!criteria.is_empty() && covered.len() == criteria.len() && result.len() <= 64000)
        .then_some(result)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::server::ticket) struct Permit {
    pub(super) number: u64,
    issue_id: i64,
    children: Vec<Child>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Child {
    number: u64,
    issue_id: i64,
    #[serde(default)]
    replacements: Vec<u64>,
}

impl Permit {
    pub(in crate::server::ticket) fn valid(&self, sandbox: &Sandbox) -> bool {
        let mut numbers = HashSet::from([self.number]);
        let mut ids = HashSet::from([self.issue_id]);
        let valid = |number: u64, id: i64| (1..=9_007_199_254_740_991).contains(&number) && id > 0;
        valid(self.number, self.issue_id)
            && self.children.len() < 100
            && self.children.iter().all(|c| {
                let mut replacements = HashSet::new();
                valid(c.number, c.issue_id)
                    && numbers.insert(c.number)
                    && ids.insert(c.issue_id)
                    && c.replacements.iter().all(|n| {
                        replacements.insert(n)
                            && self
                                .children
                                .iter()
                                .any(|child| child.number == *n && child.replacements.is_empty())
                    })
            })
            && self.children.iter().any(|c| {
                c.number == sandbox.number as u64
                    && c.issue_id == sandbox.issue_id
                    && c.replacements.is_empty()
            })
    }
}

mod evidence;

const ACTIONS: [&str; 3] = ["comment", "check", "close"];

struct Snapshot {
    revision: Value,
    plan: Value,
    children: Vec<Value>,
    rows: Vec<Value>,
    comment_id: Option<u64>,
}

// Reconstruct only the two parent changes attributed to this operation.
// No ordinary ticket read, claim or push sees this historical projection.
pub(super) fn original_parent(parent: &mut Value, steps: &[Value]) -> Option<()> {
    let closed = steps.len() == 3;
    if parent["state"] != if closed { "closed" } else { "open" }
        || closed && parent["state_reason"] != "completed"
    {
        return None;
    }
    if steps.len() >= 2 {
        let plan = &steps[1]["command"]["plan"];
        if binding::digest(&parent["body"]) != plan["after"] {
            return None;
        }
        parent["body"] = json!(acceptance::rewrite(
            parent["body"].as_str()?,
            plan["criteria"].as_array()?,
            true
        )?);
        if binding::digest(&parent["body"]) != plan["before"] {
            return None;
        }
        parent["state"] = json!("open");
    }
    Some(())
}

impl Trial {
    async fn spec_snapshot(&self, anchor: &Value, steps: &[Value]) -> Option<Snapshot> {
        let r = &self.registration;
        let sandbox = r.claim_sandbox.as_ref()?;
        let spec = sandbox.spec_acceptance.as_ref()?;
        let repo = &r.repo;
        let number = spec.number;
        let path = format!("repos/{repo}/issues/{number}");
        let revision_path = format!("{path}/spec-revision");
        r.check_identity(&|path| self.get(path)).await?;
        // A single conditional revision covers the native relations, evidence,
        // current authorization and ledger. Recheck it across all reads.
        let revision = self.get(revision_path.clone()).await?;
        let mut parent = self.get(path.clone()).await?;
        let projected = clowder_github::project(&parent, repo, number).ok()?;
        if parent["id"] != spec.issue_id
            || !projected["labels"]
                .as_array()?
                .iter()
                .any(|s| s == "type:spec")
            || projected["labels"].as_array()?.iter().any(|s| {
                matches!(
                    s.as_str(),
                    Some(
                        "type:ticket"
                            | "blocked"
                            | "ready-for-human"
                            | "wontfix"
                            | "needs-info"
                            | "needs-triage"
                    )
                )
            })
        {
            return None;
        }
        original_parent(&mut parent, steps)?;
        let body = parent["body"].as_str()?;
        let sections = constraints(body)?;
        let criteria = sections
            .first()?
            .lines()
            .skip(1)
            .filter(|s| !s.is_empty())
            .map(|s| json!(s))
            .collect::<Vec<_>>();
        let after = acceptance::rewrite(body, &criteria, false)?;
        let native = self.get(format!("{path}/sub_issues?per_page=100")).await?;
        let list = native.as_array()?;
        let summary = &parent["sub_issues_summary"];
        let mut valid = !list.is_empty()
            && list.len() < 100
            && list.len() == spec.children.len()
            && summary["total"] == list.len()
            && summary["completed"] == list.len()
            && revision["revision"].as_u64().is_some_and(|n| n > 0)
            && revision
                == json!({"number":number,"issue_id":spec.issue_id,"repo_id":r.repo_id,"actor":sandbox.actor,
                "actor_id":sandbox.actor_id,"revision":revision["revision"],"atomic":true});
        let mut numbers = HashSet::new();
        let mut children = vec![];
        let mut main = None;
        let mut reviews = HashSet::new();
        for issue in list {
            let n = issue["number"]
                .as_u64()
                .filter(|n| (1..=9_007_199_254_740_991).contains(n))?;
            let project = clowder_github::project(issue, repo, n).ok()?;
            if !numbers.insert(n) {
                return None;
            }
            let ac = match review::linked_ac(issue["body"].as_str()?, number) {
                Some(Some(ac)) => (1..=criteria.len()).find(|i| format!("AC{i:02}") == ac),
                Some(None) if criteria.len() == 1 => Some(1),
                _ => None,
            };
            let mut row =
                json!({"number":n,"title":project["title"],"state":project["state"],"ac":ac});
            let labels = project["labels"].as_array()?;
            if let Some(child) = spec
                .children
                .iter()
                .find(|child| child.number == n && child.issue_id == issue["id"])
                && issue["parent_issue_url"] == parent["url"]
                && issue["state"] == "closed"
                && ac.is_some()
                && labels.iter().any(|s| s == "type:ticket")
                && !labels.iter().any(|s| {
                    matches!(
                        s.as_str(),
                        Some(
                            "type:spec"
                                | "in-progress"
                                | "wontfix"
                                | "blocked"
                                | "ready-for-agent"
                                | "ready-for-human"
                        )
                    )
                })
                && self.get(format!("repos/{repo}/issues/{n}")).await.as_ref() == Some(issue)
            {
                if child.replacements.is_empty() {
                    if (issue["state_reason"].is_null() || issue["state_reason"] == "completed")
                        && let Some((delivery, review)) =
                            self.child_delivery(&parent, issue, child, anchor).await
                    {
                        valid &= reviews.insert(review);
                        valid &= main.get_or_insert_with(|| delivery["main"].clone())
                            == &delivery["main"];
                        row["delivery"] = delivery;
                    }
                } else if let Some(note) = self.split_comment(issue, child).await {
                    row["note"] = note;
                    row["replacements"] = json!(child.replacements);
                }
            }
            if clowder_github::contains_secret(&row.to_string()) {
                return None;
            }
            children.push(row);
        }
        let comments = self.get(format!("{path}/comments?per_page=100")).await?;
        let items = comments.as_array()?;
        valid &= parent["comments"] == items.len()
            && items.len() < if steps.is_empty() { 99 } else { 100 };
        let summary = comment(&criteria, &children);
        let mut comment_id = None;
        let mut previous = Vec::new();
        let mut prior_ids = HashSet::new();
        for (i, step) in steps.iter().enumerate() {
            let command = &step["command"];
            let operation = command["operation"].as_str()?;
            let receipt = self.get(format!("spec-acceptance/{operation}")).await?;
            let id = acceptance::verify_issue_comment(
                command,
                &receipt,
                &comments,
                command,
                &command["plan"]["comment"],
            )?;
            if command["action"] != *ACTIONS.get(i)?
                || command["previous"] != json!(previous)
                || command["merge"] != anchor["command"]["operation"]
                || command["ready"] != anchor["command"]["ready"]
                || command["actor"] != sandbox.actor
                || command["actor_id"] != sandbox.actor_id
                || command["target"]
                    != json!({"repo":repo,"repo_id":r.repo_id,"number":number,"issue_id":spec.issue_id})
                || (!step["comment_id"].is_null() && step != &receipt)
                || comment_id.is_some_and(|old| old != id)
            {
                return None;
            }
            comment_id = Some(id);
            previous.push(operation);
        }
        for item in items {
            valid &= item["issue_url"] == parent["url"] && prior_ids.insert(item["id"].as_u64()?);
            if item["id"] != json!(comment_id) && item["body"] == json!(summary) {
                valid = false;
            }
        }
        let other = items
            .iter()
            .filter(|c| c["id"] != json!(comment_id))
            .collect::<Vec<_>>();
        let plan = json!({"criteria":criteria,"before":binding::digest(&parent["body"]),"after":binding::digest(&json!(after)),
            "comment":summary,"snapshot":binding::digest(&json!([projected["title"],projected["labels"],projected["assignees"],other,native,children]))});
        if self.get(revision_path).await? != revision {
            return None;
        }
        r.check_identity(&|path| self.get(path)).await?;
        let rows = criteria
            .iter()
            .map(|criterion| json!({"criterion":criterion}))
            .collect();
        let plan = if valid && summary.is_some() {
            plan
        } else {
            Value::Null
        };
        if steps.iter().any(|step| step["command"]["plan"] != plan) {
            return None;
        }
        Some(Snapshot {
            revision,
            plan,
            rows,
            children,
            comment_id,
        })
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    merge: String,
    pub(super) approved: Option<Vec<String>>,
}

fn show(view: &mut Value, number: u64, steps: &[Value], status: &str) {
    let progress = steps
        .iter()
        .map(|step| {
            json!({"operation":step["command"]["operation"],"action":step["command"]["action"],
        "confirmed":step["comment_id"].is_number()})
        })
        .collect::<Vec<_>>();
    view["spec"] = json!({"number":number,"steps":progress,"status":status});
}

pub(super) fn available(view: &mut Value, t: &Trial, task: &DevelopmentTask) -> Option<()> {
    let grant = t
        .registration
        .claim_sandbox
        .as_ref()?
        .spec_acceptance
        .as_ref()?;
    if view["squash"]["status"] == "merged"
        && view["squash"]["ticket"] == "closed"
        && view["squash"]["tree"] == task.target.binding.tree
        && view["squash"]["ci"]["result"] == "success"
    {
        show(view, grant.number, &[], "available");
    }
    Some(())
}

impl verdict::Round<'_> {
    pub(super) async fn observe_spec(
        &self,
        view: &mut Value,
        anchor: &Value,
        current: impl Fn() -> bool,
    ) -> Option<()> {
        let t = self.trial;
        let owner = t.registration.account_id;
        let grant = t
            .registration
            .claim_sandbox
            .as_ref()?
            .spec_acceptance
            .as_ref()?;
        let db = self.state.store.development_tasks();
        let mut steps = db.spec_steps(owner, self.task).ok()?;
        if steps.is_empty() {
            return available(view, t, self.task);
        }
        show(view, grant.number, &steps, "unknown");
        if view["squash"]["status"] != "merged"
            || view["squash"]["operation"] != anchor["command"]["operation"]
        {
            return Some(());
        }
        let Some(snapshot) = t.spec_snapshot(anchor, &steps).await else {
            return Some(());
        };
        let last = steps.last_mut()?;
        let id = json!(snapshot.comment_id?);
        let target = t.registration.review_v1.as_ref()?;
        if self.state.targets.with_generation_gate(|| {
            current()
                && db
                    .confirm_review_effect(
                        owner,
                        self.login,
                        self.task,
                        target,
                        &last["command"],
                        Some(&id),
                    )
                    .is_ok()
        }) {
            // A previously lost checkbox receipt can make the earlier ticket
            // projection stale. This snapshot verified the merged child again.
            view["squash"]["ticket"] = json!("closed");
            last["comment_id"] = id;
            show(
                view,
                grant.number,
                &steps,
                if steps.len() == 3 {
                    "complete"
                } else {
                    "partial"
                },
            );
            view["spec"]["children"] = Value::Array(snapshot.children);
            view["spec"]["rows"] = Value::Array(snapshot.rows);
        }
        Some(())
    }

    pub(super) async fn spec(
        &self,
        input: &super::Input,
        mut view: Value,
        ready: &Value,
        request: &Input,
        current: impl Fn() -> bool,
    ) -> Option<Value> {
        let t = self.trial;
        let r = &t.registration;
        let owner = r.account_id;
        let task = self.task;
        let db = self.state.store.development_tasks();
        let target = r.review_v1.as_ref()?;
        let sandbox = r.claim_sandbox.as_ref()?;
        let grant = sandbox.spec_acceptance.as_ref()?;
        let pending = if let Some(key) = &input.confirmation {
            Some(t.drafts.lock().ok()?.remove(key)?)
        } else {
            None
        };
        let anchor = db.squash(owner, task).ok()??;
        let accepted = db.acceptance(owner, task).ok()?;
        let mut steps = db.spec_steps(owner, task).ok()?;
        if t.authority != task.target.binding.authority_revision
            || anchor["command"]["ready"] != *ready
            || anchor["command"]["operation"] != request.merge
            || !anchor["sha"].is_string()
            || steps.len() >= 3
            || steps.iter().any(|step| step["comment_id"].is_null())
            || db.by_request(owner, &input.request_id).ok()?.is_some()
        {
            return None;
        }
        let delivered = self.delivery(ready, &accepted, Some(&anchor), None).await?;
        if delivered["ticket"] != "closed"
            || delivered["tree"] != task.target.binding.tree
            || delivered["ci"]["result"] != "success"
        {
            return None;
        }
        view["squash"] = delivered;
        ready::show(&mut view, ready, "ready");
        acceptance::show(&mut view, &accepted, "complete");
        let mut snapshot = t.spec_snapshot(&anchor, &steps).await?;
        let mut previous = steps
            .iter()
            .map(|s| s["command"]["operation"].clone())
            .collect::<Vec<_>>();
        let mut command = json!({"actor":sandbox.actor,"actor_id":sandbox.actor_id,
            "target":{"repo":r.repo,"repo_id":r.repo_id,"number":grant.number,"issue_id":grant.issue_id},
            "operation":input.request_id,"action":ACTIONS[steps.len()],"previous":previous,
            "ready":ready,"merge":request.merge,"sha":anchor["sha"],"revision":snapshot.revision,"plan":snapshot.plan});
        let Some(preview) = pending else {
            return self.state.targets.with_generation_gate(|| {
                if !current() || db.spec_steps(owner, task).ok()? != steps {
                    return None;
                }
                db.check_ready_verdict(owner, self.login, task, target, ready)
                    .ok()?;
                show(
                    &mut view,
                    grant.number,
                    &steps,
                    if snapshot.plan.is_null() {
                        "blocked"
                    } else {
                        "preview"
                    },
                );
                if !snapshot.plan.is_null() {
                    let key = t.preview_draft_action(self.login, task, command)?;
                    let ids = acceptance::approval_ids(&key, &snapshot.rows);
                    for (row, id) in snapshot.rows.iter_mut().zip(ids) {
                        row["id"] = json!(id);
                    }
                    view["confirmation"] = json!(key);
                    view["spec"]["comment"] = snapshot.plan["comment"].clone();
                }
                view["spec"]["operation"] = json!(input.request_id);
                view["spec"]["rows"] = Value::Array(snapshot.rows);
                view["spec"]["children"] = Value::Array(snapshot.children);
                Some(view)
            });
        };
        if snapshot.plan.is_null()
            || preview.command != command
            || preview.task != *task
            || preview.login != self.login
            || request.approved.as_deref()?
                != acceptance::approval_ids(input.confirmation.as_deref()?, &snapshot.rows)
        {
            return None;
        }
        loop {
            if !self.state.targets.with_generation_gate(|| {
                current()
                    && preview.expires > Instant::now()
                    && db
                        .reserve_review_write(owner, self.login, task, target, &command)
                        .is_ok()
            }) {
                if command == preview.command {
                    return None;
                }
                show(&mut view, grant.number, &steps, "partial");
                break;
            }
            steps.push(json!({"command":command,"comment_id":null}));
            show(&mut view, grant.number, &steps, "unknown");
            let reply = Trial::read_json(
                t.client
                    .post("http://trial.invalid/spec-acceptance")
                    .json(&command),
            )
            .await;
            let Some(observed) = t.spec_snapshot(&anchor, &steps).await else {
                break;
            };
            let id = json!(observed.comment_id?);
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
                                Some(&id),
                            )
                            .is_ok()
                })
            {
                break;
            }
            steps.last_mut()?["comment_id"] = id;
            if steps.len() == 3 {
                show(&mut view, grant.number, &steps, "complete");
                view["spec"]["rows"] = Value::Array(observed.rows);
                view["spec"]["children"] = Value::Array(observed.children);
                break;
            }
            previous.push(command["operation"].clone());
            command["operation"] = json!(auth::generate_token());
            command["action"] = json!(ACTIONS[steps.len()]);
            command["previous"] = json!(previous);
            command["revision"] = observed.revision;
        }
        view["spec"]["operation"] = json!(input.request_id);
        Some(view)
    }
}

#[test]
fn spec_acceptance_requires_every_native_ticket_and_verified_replacements_per_ac() {
    let criteria = vec![json!("- [ ] AC01 first"), json!("- [ ] AC02 next")];
    let children = json!([
        {"number":41,"ac":1,"replacements":[42],"note":"note41"},
        {"number":42,"ac":1,"delivery":{"pull":"pr42","report":"proof42","acceptance":"ticket42"}},
        {"number":43,"ac":2,"delivery":{"pull":"pr43","report":"proof43","acceptance":"ticket43"}}
    ]);
    let plan = |children: &Value| comment(&criteria, children.as_array().unwrap());
    let summary = plan(&children).unwrap();
    assert!(
        summary.contains("AC01 PASS")
            && summary.contains("proof42")
            && summary.contains("ticket43")
    );
    for (row, field, value) in [
        (0, "note", Value::Null),
        (0, "replacements", json!([44])),
        (0, "replacements", json!([43])),
        (0, "replacements", json!([41])),
        (1, "delivery", Value::Null),
        (2, "ac", json!(1)),
        (2, "delivery", json!({"pull":"pr43"})),
        (
            2,
            "delivery",
            json!({"pull":"pr42","report":"proof43","acceptance":"ticket43"}),
        ),
    ] {
        let mut changed = children.clone();
        changed[row][field] = value;
        assert!(plan(&changed).is_none());
    }
    let mut changed = children;
    changed
        .as_array_mut()
        .unwrap()
        .push(json!({"number":44,"ac":1}));
    assert!(plan(&changed).is_none());
}
