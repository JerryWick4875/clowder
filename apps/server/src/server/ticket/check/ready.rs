//! A separate owner confirmation for the exact draft and latest merge checks.
use super::*;

// The sandbox supplies one complete latest run per job for this PR.
// None means even the run metadata is unsafe to display. A failed snapshot
// keeps links to failed runs visible without issuing a confirmation.
pub(super) fn checks(
    mut ci: Value,
    target: &Value,
    pull: &Value,
    title: &str,
) -> Option<(Value, bool)> {
    let jobs = ci["checks"].as_array()?;
    if ci
        != json!({"target":target,"pull":pull,"title":title,"merge_tree":target["tree"],"checks":jobs})
    {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    let mut runs = std::collections::HashSet::new();
    let mut passed = true;
    let positive = |v: &Value| {
        v.as_u64()
            .filter(|n| (1..=9_007_199_254_740_991).contains(n))
    };
    for job in jobs {
        let name = (job["workflow"].as_str()?, job["job"].as_str()?);
        let optional = match name {
            ("ci", "check") | ("pr-title", "title") => false,
            ("ci-base-change", "base-change-check") => true,
            _ => return None,
        };
        let result = job["result"].as_str()?;
        if !seen.insert(name)
            || !runs.insert(positive(&job["run"])?)
            || positive(&job["attempt"]).is_none()
            || job.as_object()?.len() != 8
            || job["head"] != target["head"]
            || job["base"] != target["base_sha"]
            || job["tree"] != target["tree"]
            || !matches!(
                result,
                "success"
                    | "failure"
                    | "cancelled"
                    | "skipped"
                    | "pending"
                    | "timed_out"
                    | "neutral"
                    | "stale"
                    | "action_required"
                    | "startup_failure"
            )
        {
            return None;
        }
        passed &= result == "success" || optional && result == "skipped";
    }
    passed &= seen.contains(&("ci", "check")) && seen.contains(&("pr-title", "title"));
    // Canonicalize only after validating every job, including duplicates.
    ci["checks"]
        .as_array_mut()?
        .sort_by_key(|job| match job["workflow"].as_str() {
            Some("ci") => 0,
            Some("pr-title") => 1,
            _ => 2,
        });
    Some((ci, passed))
}

impl Trial {
    // Historical receipts may follow an already confirmed transition. Never
    // settle an ambiguous Ready request from the draft or publication route.
    pub(super) async fn confirmed_transition(
        &self,
        state: &AppState,
        login: i64,
        task: &DevelopmentTask,
        permit: &WorktreePermit,
        generation: u64,
        ready: &Value,
    ) -> Option<()> {
        let owner = self.registration.account_id;
        let target = self.registration.review_v1.as_ref()?;
        let db = state.store.development_tasks();
        if !self.registration.claim_sandbox.as_ref()?.ready_pr
            || db.verdict(owner, task).ok()?? != ready["verdict"]
        {
            return None;
        }
        let id = ready["verdict"]["review"].as_str()?;
        let prior = db.review(owner, login, task, target, Some(id)).ok()??;
        let round = verdict::Round {
            trial: self,
            state,
            task,
            permit,
            login,
            prior: &prior,
        };
        let steps = db.acceptance(owner, task).ok()?;
        let saved = db.squash(owner, task).ok()?;
        if saved.is_some()
            || round
                .verified_ready(ready, generation, &steps)
                .await
                .is_none()
        {
            // Draft and publication lookups must never settle a pending merge.
            if saved.as_ref().is_some_and(|r| r["sha"].is_null()) {
                return None;
            }
            let delivered = round.delivery(ready, &steps, saved.as_ref(), None).await?;
            if !delivered["ticket"].is_string() {
                return None;
            }
            let record = db.publication(owner, task, None).ok()??;
            if self
                .published_comment(&record.publication, record.receipt.as_ref()?)
                .await?
                .1
                != ready["verdict"]["comment"]
            {
                return None;
            }
        }
        state
            .targets
            .with_generation_current(&permit.environment_id, generation, || {
                db.check_ready_verdict(owner, login, task, target, ready)
                    .ok()
            })?
    }
}

impl verdict::Round<'_> {
    async fn ci(&self, verdict: &Value) -> Option<(Value, bool)> {
        let t = self.trial;
        let pull = &verdict["pull"];
        let number = pull["number"].as_u64()?;
        let draft = self
            .state
            .store
            .development_tasks()
            .draft(t.registration.account_id, self.task)
            .ok()??;
        let ci = t
            .get(format!("repos/{}/pulls/{number}/ci", self.permit.repo))
            .await?;
        checks(
            ci,
            &verdict["target"],
            pull,
            draft.intent["title"].as_str()?,
        )
    }

    pub(super) async fn promote(
        &self,
        input: &Input,
        mut view: Value,
        verdict: Value,
        preview: Option<DraftPending>,
        current: impl Fn() -> bool,
    ) -> Option<Value> {
        let t = self.trial;
        let owner = t.registration.account_id;
        let target = t.registration.review_v1.as_ref()?;
        let db = self.state.store.development_tasks();
        let (ci, passed) = self.ci(&verdict).await?;
        let command = json!({"operation":input.request_id,"verdict":verdict,"ci":ci});
        let Some(preview) = preview else {
            return self.state.targets.with_generation_gate(|| {
                if !current()
                    || db.by_request(owner, &input.request_id).ok()?.is_some()
                    || db
                        .check_ready_verdict(owner, self.login, self.task, target, &command)
                        .is_err()
                {
                    return None;
                }
                let status = if passed { "preview" } else { "blocked" };
                show(&mut view, &command, status);
                if passed {
                    view["confirmation"] =
                        json!(t.preview_draft_action(self.login, self.task, command)?);
                }
                Some(view)
            });
        };
        if !passed
            || preview.command != command
            || preview.task != *self.task
            || preview.login != self.login
        {
            return None;
        }
        self.state.targets.with_generation_gate(|| {
            if !current() || preview.expires <= Instant::now() {
                return None;
            }
            db.reserve_review_write(owner, self.login, self.task, target, &command)
                .ok()
        })?;
        let reply =
            Trial::read_json(t.client.post("http://trial.invalid/ready").json(&command)).await;
        let acknowledged =
            reply.as_ref() == Some(&command) && self.state.targets.with_generation_gate(current);
        self.observe_ready(view, &command, acknowledged).await
    }

    // The creation receipt remains immutable. Only this readback expects an
    // open non-draft, and only with the exact operation in the sandbox ledger.
    pub(super) async fn verified_ready(
        &self,
        command: &Value,
        generation: u64,
        steps: &[Value],
    ) -> Option<(Preview, Option<u64>)> {
        let t = self.trial;
        let owner = t.registration.account_id;
        let db = self.state.store.development_tasks();
        let id = command["operation"].as_str()?;
        let verdict = &command["verdict"];
        if steps
            .first()
            .is_some_and(|s| s["command"]["ready"] != *command)
            || t.get(format!("ready/{id}")).await? != *command
        {
            return None;
        }
        let published = db.publication(owner, self.task, None).ok()??;
        if published.publication["operation"] != verdict["publication"]
            || t.published_comment(&published.publication, published.receipt.as_ref()?)
                .await?
                .1
                != verdict["comment"]
        {
            return None;
        }
        let draft = db.draft(owner, self.task).ok()??;
        let receipt = t.get(format!("drafts/{}", draft.request_id)).await?;
        let (source, mut now, preview, accepted) = t
            .draft_snapshot(
                self.state,
                self.task,
                self.permit,
                generation,
                &draft.request_id,
                steps,
            )
            .await?;
        if source["target"] != verdict["target"]
            || source["push_request"] != verdict["push_request"]
            || now["pulls"][0]["draft"] != false
        {
            return None;
        }
        now["pulls"][0]["draft"] = json!(true);
        if draft::verified(&draft.intent, &receipt, &now, &source["target"])? != verdict["pull"] {
            return None;
        }
        let (ci, passed) = self.ci(verdict).await?;
        (passed && ci == command["ci"]).then_some((preview, accepted))
    }

    pub(super) async fn observe_ready(
        &self,
        mut view: Value,
        command: &Value,
        lookup: bool,
    ) -> Option<Value> {
        let t = self.trial;
        let owner = t.registration.account_id;
        let db = self.state.store.development_tasks();
        let target = t.registration.review_v1.as_ref()?;
        let env = &self.permit.environment_id;
        view["status"] = json!("historical");
        view["ready"] = json!({"operation":command["operation"],"status":"unknown"});
        let steps = db.acceptance(owner, self.task).ok()?;
        let enabled = t.registration.claim_sandbox.as_ref()?.ticket_acceptance;
        if enabled && !steps.is_empty() {
            acceptance::show(&mut view, &steps, "unknown");
        }
        let squash = t.registration.claim_sandbox.as_ref()?.squash_merge && steps.len() == 3;
        let saved = if squash {
            db.squash(owner, self.task).ok()?
        } else {
            None
        };
        if lookup
            && saved.is_none()
            && let Some(generation) = self.state.presence.current_generation(env)
            && let Some((_, accepted)) = self.verified_ready(command, generation, &steps).await
            && self
                .state
                .targets
                .with_generation_current(env, generation, || {
                    db.confirm_review_write(owner, self.login, self.task, target, command)
                        .is_ok()
                        && steps.last().is_none_or(|step| {
                            db.confirm_review_effect(
                                owner,
                                self.login,
                                self.task,
                                target,
                                &step["command"],
                                Some(&json!(accepted)),
                            )
                            .is_ok()
                        })
                })
                == Some(true)
        {
            show(&mut view, command, "ready");
            if enabled {
                acceptance::show(
                    &mut view,
                    &steps,
                    match steps.len() {
                        0 => "available",
                        3 => "complete",
                        _ => "partial",
                    },
                );
            }
        }
        if squash && lookup {
            if view["acceptance"]["status"] == "complete" {
                view["squash"] = json!({"status":"available"});
            } else if steps.iter().all(|s| s["comment_id"].is_number()) {
                let generation = self.state.presence.current_generation(env);
                let current = || {
                    generation.is_some_and(|gen_id| {
                        self.state.targets.is_generation_current_locked(env, gen_id)
                    })
                };
                self.observe_squash(&mut view, command, &steps, saved.as_ref(), None, current)
                    .await?;
                if t.registration
                    .claim_sandbox
                    .as_ref()?
                    .spec_acceptance
                    .is_some()
                    && let Some(anchor) = saved
                    && anchor["sha"].is_string()
                {
                    self.observe_spec(&mut view, &anchor, current).await?;
                }
            }
        }
        db.review(
            owner,
            self.login,
            self.task,
            target,
            Some(self.prior["operation"].as_str()?),
        )
        .ok()??;
        Some(view)
    }
}

pub(super) fn show(view: &mut Value, command: &Value, status: &str) {
    let verdict = &command["verdict"];
    view["status"] = json!("saved");
    view["passed"] = json!(true);
    view["ready"] = json!({"operation":command["operation"],"status":status,
        "actor":verdict["actor"], "comment":verdict["comment"], "ci":command["ci"]});
}

#[test]
fn ready_pr_requires_both_workflows_and_the_actual_merge_tree() {
    let target = json!({"head":"h","base_sha":"b","tree":"t","parents":["b"]});
    let pull = json!({"id":17});
    let job = |workflow, name, run, result| {
        json!({"workflow":workflow,"job":name,"run":run,"attempt":1,
        "result":result,"head":"h","base":"b","tree":"t"})
    };
    let snapshot = json!({"target":target,"pull":pull,"title":"title","merge_tree":"t",
        "checks":[job("ci","check",1,"success"),job("pr-title","title",2,"success")]});
    let snapshot_of = |v: &Value| checks(v.clone(), &target, &pull, "title");
    let accepts = |v: &Value| snapshot_of(v).is_some_and(|(_, passed)| passed);
    assert!(accepts(&snapshot));
    let mut edited = snapshot.clone();
    edited["checks"].as_array_mut().unwrap().push(job(
        "ci-base-change",
        "base-change-check",
        3,
        "skipped",
    ));
    assert!(accepts(&edited));
    let mut reversed = edited.clone();
    reversed["checks"].as_array_mut().unwrap().reverse();
    assert_eq!(snapshot_of(&edited), snapshot_of(&reversed));
    edited["checks"][2]["result"] = json!("cancelled");
    assert!(!accepts(&edited));
    for i in 0..2 {
        let mut v = snapshot.clone();
        v["checks"].as_array_mut().unwrap().remove(i);
        assert!(!accepts(&v));
        for result in ["skipped", "failure", "cancelled", "pending"] {
            let mut v = snapshot.clone();
            v["checks"][i]["result"] = json!(result);
            assert!(!accepts(&v));
        }
    }
    for key in ["merge_tree", "target", "pull", "title", "checks"] {
        let mut v = snapshot.clone();
        v[key] = json!("stale");
        assert!(!accepts(&v));
    }
    for key in ["workflow", "job", "head", "base", "tree", "run", "attempt"] {
        let mut v = snapshot.clone();
        v["checks"][0][key] = json!("stale");
        assert!(!accepts(&v));
    }
    let mut duplicate = snapshot.clone();
    duplicate["checks"]
        .as_array_mut()
        .unwrap()
        .push(snapshot["checks"][0].clone());
    assert!(!accepts(&duplicate));
    duplicate["checks"][2]["run"] = json!(3);
    assert!(!accepts(&duplicate));
    let mut duplicate_run = snapshot.clone();
    duplicate_run["checks"][1]["run"] = json!(1);
    assert!(!accepts(&duplicate_run));
}
