//! One confirmed squash on the credential-free single-ticket sandbox.
use super::*;

fn allowed(rules: &Value, verdict: &Value) -> bool {
    rules["revision"].as_u64().is_some_and(|r| r > 0)
        && rules
            == &json!({"actor":verdict["actor"],"actor_id":verdict["actor_id"],
            "pull":verdict["pull"],"target":verdict["target"],"revision":rules["revision"],
            "maintainer":true,"allowed":true,"atomic":true,"squash":true,"delete_branch":false})
}

fn object_id(value: &Value, target: &Value) -> bool {
    value.as_str().is_some_and(|s| {
        matches!(s.len(), 40 | 64)
            && target["head"]
                .as_str()
                .is_some_and(|head| head.len() == s.len())
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && s.bytes().any(|b| b != b'0')
    })
}

fn commit_tree<'a>(
    commit: &'a Value,
    ready: &Value,
    sha: &Value,
    main: &Value,
) -> Option<&'a Value> {
    let verdict = &ready["verdict"];
    let target = &verdict["target"];
    let tree = &commit["tree"];
    let expected = json!({"repo_id":target["repo_id"],"sha":sha,"tree":tree,"parents":[target["base_sha"]],
        "title":ready["ci"]["title"],"body":verdict["body"],"main":main,"on_main":true});
    (object_id(tree, target)
        && object_id(main, target)
        && main != &target["base_sha"]
        && main != &target["head"]
        && commit == &expected)
        .then_some(tree)
}

impl verdict::Round<'_> {
    // Never accept this historical projection in the claim/write paths.
    async fn ticket_state(&self, steps: &[Value]) -> Option<Value> {
        let t = self.trial;
        let number = self.task.target.ticket.number;
        let mut preview = t
            .registration
            .preview(number as u64, |path| t.get(path))
            .await?;
        let state = preview.ticket["state"].clone();
        if state == "closed" {
            let reasons = preview.ticket["reasons"].as_array_mut()?;
            if reasons.first()? != "closed" {
                return None;
            }
            reasons.remove(0);
            preview.ticket["state"] = json!("open");
        }
        let comments = t
            .get(format!(
                "repos/{}/issues/{number}/comments?per_page=100",
                self.permit.repo
            ))
            .await?;
        t.original_ticket(steps, &mut preview, &comments).await?;
        Some(state)
    }

    // Read the actual PR independently of the operation ledger. External
    // merges are observations only and cannot resolve a local reservation.
    pub(super) async fn delivery(
        &self,
        ready: &Value,
        steps: &[Value],
        saved: Option<&Value>,
        reply: Option<&Value>,
    ) -> Option<Value> {
        let t = self.trial;
        let owner = t.registration.account_id;
        let db = self.state.store.development_tasks();
        let verdict = &ready["verdict"];
        let target = &verdict["target"];
        let repo = &self.permit.repo;
        let sandbox = t.registration.claim_sandbox.as_ref()?;
        if !sandbox.squash_merge
            || verdict["actor"] != sandbox.actor
            || verdict["actor_id"] != sandbox.actor_id
            || target["repo"] != *repo
            || target["repo_id"] != t.registration.repo_id
            || target["number"] != sandbox.number
            || target["issue_id"] != sandbox.issue_id
            || steps.len() != 3
            || !steps
                .iter()
                .all(|s| s["comment_id"].is_number() && s["command"]["ready"] == *ready)
        {
            return None;
        }
        t.registration.check_identity(&|path| t.get(path)).await?;
        let receipt = if let Some(record) = saved {
            let command = &record["command"];
            let op = command["operation"].as_str()?;
            let ledger = t.get(format!("squashes/{op}")).await?;
            if command["ready"] != *ready
                || !object_id(&ledger["sha"], target)
                || (!record["sha"].is_null() && record["sha"] != ledger["sha"])
                || ledger != json!({"command":command,"sha":ledger["sha"]})
                || reply.is_some_and(|r| *r != ledger)
            {
                return None;
            }
            Some(ledger)
        } else {
            None
        };
        let mut current = t
            .get(format!(
                "repos/{repo}/draft-target/{}",
                self.task.target.ticket.number
            ))
            .await?;
        let pull = &current["pulls"][0];
        let merge = &pull["merge"];
        let op = merge["operation"].as_str()?.to_owned();
        let sha = merge["sha"].clone();
        let main = current["target"]["base_sha"].clone();
        if !object_id(&sha, target)
            || sha == target["base_sha"]
            || sha == target["head"]
            || !clowder_protocol::is_valid_chat_request_id(&op)
            || clowder_github::contains_secret(&op)
            || pull["state"] != "merged"
            || pull["draft"] != false
            || pull["body"] != verdict["body"]
            || merge
                != &json!({"method":"squash","actor":verdict["actor"],"actor_id":verdict["actor_id"],"operation":op,
            "sha":sha,"ready":ready["operation"],"release":steps[2]["command"]["operation"],"external":saved.is_none()})
        {
            return None;
        }
        if receipt.is_some_and(|r| r["command"]["operation"] != op || r["sha"] != sha) {
            return None;
        }
        let draft = db.draft(owner, self.task).ok()??;
        let receipt = t.get(format!("drafts/{}", draft.request_id)).await?;
        let pull = &mut current["pulls"][0];
        pull.as_object_mut()?.remove("merge");
        pull["state"] = json!("open");
        pull["draft"] = json!(true);
        pull["body"] = draft.intent["body"].clone();
        *current.get_mut("target")?.get_mut("base_sha")? = target["base_sha"].clone();
        if draft::verified(&draft.intent, &receipt, &current, target)? != verdict["pull"]
            || t.get(format!("ready/{}", ready["operation"].as_str()?))
                .await?
                != *ready
            || t.get(format!("verdicts/{}", verdict["operation"].as_str()?))
                .await?
                != *verdict
        {
            return None;
        }
        let path = format!("repos/{repo}/commits/{}", sha.as_str()?);
        let commit = t.get(path.clone()).await?;
        let tree = commit_tree(&commit, ready, &sha, &main)?;
        let prior = ready["ci"]["checks"].as_array()?;
        let ci = t
            .get(format!("{path}/ci"))
            .await
            .and_then(|v| main_ci(&v, t.registration.repo_id, &sha, tree))
            .filter(|job| prior.iter().all(|pr| pr["run"] != job["run"]));
        let ticket = self.ticket_state(steps).await;
        t.registration.check_identity(&|path| t.get(path)).await?;
        Some(
            json!({"operation":op,"status":"merged","external":saved.is_none(),"sha":sha,"tree":tree,"ticket":ticket,"ci":ci}),
        )
    }

    pub(super) async fn squash(
        &self,
        input: &Input,
        mut view: Value,
        ready: &Value,
        current: impl Fn() -> bool,
    ) -> Option<Value> {
        let t = self.trial;
        let owner = t.registration.account_id;
        let db = self.state.store.development_tasks();
        let task = self.task;
        let target = t.registration.review_v1.as_ref()?;
        let preview = if let Some(key) = &input.confirmation {
            Some(t.drafts.lock().ok()?.remove(key)?)
        } else {
            None
        };
        let steps = db.acceptance(owner, task).ok()?;
        let verdict = &ready["verdict"];
        let b = &task.target.binding;
        if t.authority != b.authority_revision
            || steps.len() != 3
            || !steps.iter().all(|s| s["comment_id"].is_number())
            || db.squash(owner, task).ok()?.is_some()
            || db.by_request(owner, &input.request_id).ok()?.is_some()
        {
            return None;
        }
        self.verified_ready(ready, b.generation, &steps).await?;
        let rules = t
            .get(format!(
                "repos/{}/pulls/{}/squash",
                self.permit.repo,
                verdict["pull"]["number"].as_u64()?
            ))
            .await
            .unwrap_or_default();
        let previous = steps
            .iter()
            .map(|s| &s["command"]["operation"])
            .collect::<Vec<_>>();
        let command = json!({"operation":input.request_id,"rules":rules,"ready":ready,"previous":previous,
            "comment_id":steps[2]["comment_id"],"plan":steps[2]["command"]["plan"]});
        ready::show(&mut view, ready, "ready");
        acceptance::show(&mut view, &steps, "complete");
        let Some(preview) = preview else {
            return self.state.targets.with_generation_gate(|| {
                if !current() || db.squash(owner, task).ok()?.is_some() {
                    return None;
                }
                db.check_ready_verdict(owner, self.login, task, target, ready)
                    .ok()?;
                let status = if allowed(&rules, verdict) {
                    view["confirmation"] =
                        json!(t.preview_draft_action(self.login, task, command)?);
                    "preview"
                } else {
                    "blocked"
                };
                view["squash"] = json!({"operation":input.request_id,"status":status});
                Some(view)
            });
        };
        if !allowed(&rules, verdict)
            || preview.login != self.login
            || preview.task != *task
            || preview.command != command
        {
            return None;
        }
        self.state.targets.with_generation_gate(|| {
            if !current() || preview.expires <= Instant::now() {
                return None;
            }
            db.reserve_review_write(owner, self.login, task, target, &command)
                .ok()
        })?;
        let reply = Trial::read_json(
            t.client
                .post("http://trial.invalid/squashes")
                .json(&command),
        )
        .await
        .unwrap_or_default();
        let saved = db.squash(owner, task).ok()??;
        self.observe_squash(
            &mut view,
            ready,
            &steps,
            Some(&saved),
            Some(&reply),
            current,
        )
        .await?;
        Some(view)
    }

    pub(super) async fn observe_squash(
        &self,
        view: &mut Value,
        ready: &Value,
        steps: &[Value],
        saved: Option<&Value>,
        reply: Option<&Value>,
        current: impl Fn() -> bool,
    ) -> Option<()> {
        let t = self.trial;
        let owner = t.registration.account_id;
        let db = self.state.store.development_tasks();
        let target = t.registration.review_v1.as_ref()?;
        if let Some(record) = saved {
            view["squash"] = json!({"operation":record["command"]["operation"],"status":"unknown"});
        }
        if let Some(outcome) = self.delivery(ready, steps, saved, reply).await
            && self.state.targets.with_generation_gate(|| {
                if !current() {
                    return false;
                }
                if let Some(record) = saved {
                    db.confirm_review_effect(
                        owner,
                        self.login,
                        self.task,
                        target,
                        &record["command"],
                        Some(&outcome["sha"]),
                    )
                    .is_ok()
                } else {
                    db.squash(owner, self.task).is_ok_and(|v| v.is_none())
                        && db
                            .check_ready_verdict(owner, self.login, self.task, target, ready)
                            .is_ok()
                }
            })
        {
            view["squash"] = outcome;
        }
        if !view["squash"].is_null() {
            ready::show(view, ready, "ready");
            acceptance::show(view, steps, "complete");
        }
        Some(())
    }
}

fn main_ci(job: &Value, repo_id: u64, sha: &Value, tree: &Value) -> Option<Value> {
    let positive = |v: &Value| {
        v.as_u64()
            .filter(|n| (1..=9_007_199_254_740_991).contains(n))
    };
    let run = positive(&job["run"])?;
    let attempt = positive(&job["attempt"])?;
    let result = job["result"].as_str()?;
    (matches!(
        result,
        "success"
            | "failure"
            | "cancelled"
            | "pending"
            | "skipped"
            | "timed_out"
            | "neutral"
            | "stale"
            | "action_required"
            | "startup_failure"
    ) && job
        == &json!({"repo_id":repo_id,"sha":sha,"tree":tree,"branch":"main","event":"push",
        "workflow":"ci","job":"check","run":run,"attempt":attempt,"result":result}))
        .then(|| json!({"run":run,"attempt":attempt,"result":result}))
}

#[test]
fn squash_merge_denies_incomplete_rules_and_binds_the_exact_maintainer_and_versions() {
    let verdict = json!({"actor":"owner","actor_id":9,"pull":{"id":123},"target":{"base_sha":"a","head":"b","tree":"c"}});
    let rules = json!({"actor":"owner","actor_id":9,"pull":{"id":123},"target":verdict["target"],
        "revision":7,"maintainer":true,"allowed":true,"atomic":true,"squash":true,"delete_branch":false});
    assert!(allowed(&rules, &verdict));
    for key in rules.as_object().unwrap().keys() {
        let mut edited = rules.clone();
        edited.as_object_mut().unwrap().remove(key);
        assert!(!allowed(&edited, &verdict));
        edited[key] = json!(!rules[key].as_bool().unwrap_or(false));
        assert!(!allowed(&edited, &verdict));
    }
}

#[test]
fn squash_merge_main_ci_is_specific_to_this_push_and_attempt() {
    let sha = json!("a".repeat(40));
    let tree = json!("b".repeat(40));
    let mut job = json!({"repo_id":99,"sha":sha,"tree":tree,"branch":"main","event":"push",
        "workflow":"ci","job":"check","run":36,"attempt":2,"result":"success"});
    let observe = |v: &Value| main_ci(v, 99, &sha, &tree);
    assert_eq!(observe(&job).unwrap()["result"], "success");
    for key in [
        "repo_id", "sha", "tree", "branch", "event", "workflow", "job", "run", "attempt", "result",
    ] {
        let mut changed = job.clone();
        changed[key] = json!("other");
        assert!(observe(&changed).is_none());
    }
    for result in ["failure", "pending", "cancelled", "skipped"] {
        job["result"] = json!(result);
        assert_eq!(observe(&job).unwrap()["result"], result);
    }
}
