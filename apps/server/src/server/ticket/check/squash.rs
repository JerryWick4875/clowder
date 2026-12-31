//! One confirmed squash on the credential-free single-ticket sandbox.
use super::*;

pub(super) fn allowed(rules: &Value, verdict: &Value) -> bool {
    rules["revision"].as_u64().is_some_and(|r| r > 0)
        && rules
            == &json!({"actor":verdict["actor"],"actor_id":verdict["actor_id"],
            "pull":verdict["pull"],"target":verdict["target"],"revision":rules["revision"],
            "maintainer":true,"allowed":true,"atomic":true,"squash":true,"delete_branch":false})
}

pub(super) fn object_id(value: &Value, target: &Value) -> bool {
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
        let r = &t.registration;
        let parent = r
            .claim_sandbox
            .as_ref()?
            .spec_acceptance
            .as_ref()
            .map(|s| format!("repos/{}/issues/{}", r.repo, s.number));
        let mut preview = r
            .preview(number as u64, |path| {
                let historical = parent.as_ref() == Some(&path);
                async move {
                    let mut value = t.get(path).await?;
                    if historical {
                        let progress = self
                            .state
                            .store
                            .development_tasks()
                            .spec_steps(r.account_id, self.task)
                            .ok()?;
                        if progress.len() >= 2 && progress[1]["comment_id"].is_number() {
                            spec::original_parent(&mut value, &progress)?;
                        }
                    }
                    Some(value)
                }
            })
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
        if t.registration
            .claim_sandbox
            .as_ref()?
            .spec_acceptance
            .is_some()
        {
            spec::available(&mut view, t, task)?;
        }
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

// A managed branch cannot use the single-ticket push permit. Read the same
// sandbox's actual external merge, never synthesize a local squash receipt.
fn release_commit(
    ready: &Value,
    sha: &Value,
    main: &Value,
    commit: &Value,
    job: &Value,
) -> Option<Value> {
    let target = &ready["verdict"]["target"];
    let tree = commit_tree(commit, ready, sha, main)?;
    let ci = main_ci(job, target["repo_id"].as_u64()?, sha, tree)?;
    (object_id(sha, target)
        && *sha != target["base_sha"]
        && *sha != target["head"]
        && *tree == target["tree"]
        && ci["result"] == "success"
        && ready["ci"]["checks"]
            .as_array()?
            .iter()
            .all(|j| j["run"] != ci["run"]))
    .then_some(ci)
}

pub(super) fn operation(v: &Value) -> Option<&str> {
    v.as_str().filter(|id| {
        clowder_protocol::is_valid_chat_request_id(id) && !clowder_github::contains_secret(id)
    })
}

// Undo only the observed close, acceptance and optional owner's claim.
// The remaining ticket, parent and dependencies must match the creation.
fn release_selection(
    mut ticket: Value,
    selection: &str,
    verdict: &Value,
    criteria: &[Value],
    comments: &Value,
) -> Option<()> {
    if ticket["assignees"] != json!([]) {
        if ticket["assignees"] != json!([verdict["actor"]])
            || ticket["assignee_ids"] != json!([verdict["actor_id"]])
        {
            return None;
        }
        ticket["assignees"] = json!([]);
        ticket["assignee_ids"] = json!([]);
    }
    if !ticket["latest_claim"].is_null() {
        let mut claims = comments.as_array()?.iter().filter(|c| {
            c["body"].as_str().is_some_and(|body| {
                body.lines()
                    .any(|line| line.trim_start().to_ascii_lowercase().starts_with("agent:"))
            })
        });
        let item = claims.next()?;
        if claims.next().is_some()
            || item["id"] != ticket["latest_claim"]["id"]
            || item["user"]["id"] != verdict["actor_id"]
            || item["user"]["login"] != verdict["actor"]
        {
            return None;
        }
        ticket["latest_claim"] = Value::Null;
    }
    let labels = ticket["labels"].as_array_mut()?;
    if !labels.iter().any(|l| l == "ready-for-agent") {
        labels.push(json!("ready-for-agent"));
        labels.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    }
    ticket["acceptance"] = json!(criteria);
    ticket["state"] = json!("open");
    ticket["reasons"] = json!([]);
    ticket["candidate"] = json!(true);
    (binding::digest(&ticket) == selection).then_some(())
}

impl Trial {
    pub(in crate::server::ticket) async fn release_delivery(
        &self,
        task: &DevelopmentTask,
        version: &WorktreeVersion,
    ) -> Option<Value> {
        let r = &self.registration;
        let repo = &r.repo;
        let b = &task.target.binding;
        let ticket = &task.target.ticket;
        let number = ticket.number;
        let target = json!({"repo":repo,"repo_id":ticket.repository_id,"number":number,"issue_id":ticket.ticket_id,
            "branch":b.branch,"base":"main","base_sha":b.base,"head":version.head,"tree":version.tree,"parents":[b.base]});
        let current_path = format!("repos/{repo}/draft-target/{number}");
        r.check_identity(&|path| self.get(path)).await?;
        let current = self.get(current_path.clone()).await?;
        let (ready, draft, ci, job) = self
            .merged_ticket(&current, &target, &task.task_id, &task.attempt_id, true)
            .await?;
        let merge = &current["pulls"][0]["merge"];
        let sha = &merge["sha"];
        let release = operation(&merge["release"])?;
        let path = format!("repos/{repo}/commits/{}", sha.as_str()?);
        let preview = r.preview(number as u64, |path| self.get(path)).await?;
        if preview.ticket["state"] != "closed"
            || preview.ticket["parent"]["issue_id"] != draft["parent_id"]
            || preview.ticket["parent"]["number"] != draft["parent"]
        {
            return None;
        }
        let archive = self
            .release_archive(
                &ready,
                release,
                preview,
                version,
                Some(&task.creation.as_ref()?.digest),
            )
            .await
            .map(|archive| archive["digest"].clone());
        if self.get(current_path).await? != current || self.get(format!("{path}/ci")).await? != job
        {
            return None;
        }
        r.check_identity(&|path| self.get(path)).await?;
        Some(
            json!({"pull":draft["created"]["number"],"sha":sha,"ci":ci,"main":current["target"]["base_sha"],
            "record":binding::digest(&current),"archive":archive}),
        )
    }

    pub(super) async fn merged_ticket(
        &self,
        current: &Value,
        target: &Value,
        task_id: &str,
        attempt_id: &str,
        external: bool,
    ) -> Option<(Value, Value, Value, Value)> {
        let r = &self.registration;
        let actor = r.claim_sandbox.as_ref()?;
        let repo = &r.repo;
        let [pull] = current["pulls"].as_array()?.as_slice() else {
            return None;
        };
        let merge = &pull["merge"];
        let sha = &merge["sha"];
        let main = &current["target"]["base_sha"];
        let ready_id = operation(&merge["ready"])?;
        let release = operation(&merge["release"])?;
        let ready = self.get(format!("ready/{ready_id}")).await?;
        let verdict = &ready["verdict"];
        let verdict_id = operation(&verdict["operation"])?;
        let draft_id = operation(&verdict["draft_request"])?;
        let draft = self.get(format!("drafts/{draft_id}")).await?;
        let mut original = current.clone();
        let old = &mut original["pulls"][0];
        old.as_object_mut()?.remove("merge")?;
        old["state"] = json!("open");
        old["draft"] = json!(true);
        old["body"] = draft["body"].clone();
        *original.get_mut("target")?.get_mut("base_sha")? = target["base_sha"].clone();
        let mut intent = draft.clone();
        intent.as_object_mut()?.remove("created")?;
        let pr = draft::verified(&intent, &draft, &original, target)?;
        if !object_id(sha, target)
            || !object_id(main, target)
            || target["head"] == target["base_sha"]
            || merge
                != &json!({"method":"squash","actor":actor.actor,"actor_id":actor.actor_id,
            "operation":operation(&merge["operation"])?,"sha":sha,"ready":ready_id,"release":release,"external":external})
            || pull["state"] != "merged"
            || pull["draft"] != false
            || pull["body"] != verdict["body"]
            || pull["body"].as_str()?.trim().is_empty()
            || draft["operation"] != draft_id
            || draft["draft"] != true
            || (external && verdict["before"] != draft["body"])
            || verdict["target"] != *target
            || !object_id(&draft["target"]["head"], target)
            || !object_id(&draft["target"]["tree"], target)
            || [&draft, verdict].iter().any(|v| {
                v["task_id"] != task_id
                    || v["attempt_id"] != attempt_id
                    || v["actor"] != actor.actor
                    || v["actor_id"] != actor.actor_id
            })
            || ready["operation"] != ready_id
            || verdict["pull"] != pr
            || verdict["passed"] != true
            || verdict["open"] != json!([])
            || self.get(format!("verdicts/{verdict_id}")).await? != *verdict
            || !ready::checks(ready["ci"].clone(), target, &pr, draft["title"].as_str()?)?.1
        {
            return None;
        }
        let path = format!("repos/{repo}/commits/{}", sha.as_str()?);
        let commit = self.get(path.clone()).await?;
        let job = self.get(format!("{path}/ci")).await?;
        let ci = release_commit(&ready, sha, main, &commit, &job)?;
        Some((ready, draft, ci, job))
    }

    pub(super) async fn release_archive(
        &self,
        ready: &Value,
        release: &str,
        mut preview: Preview,
        version: &WorktreeVersion,
        selection: Option<&str>,
    ) -> Option<Value> {
        let verdict = &ready["verdict"];
        let target = &verdict["target"];
        let repo = &self.registration.repo;
        let number = target["number"].as_u64()?;
        let receipt = self.get(format!("acceptance/{release}")).await?;
        let command = &receipt["command"];
        let plan = &command["plan"];
        let comments = self
            .get(format!(
                "repos/{repo}/issues/{number}/comments?per_page=100"
            ))
            .await?;
        let criteria = plan["criteria"].as_array()?;
        let before = acceptance::rewrite(&preview.body, criteria, true)?;
        if command["operation"] != release
            || command["action"] != "release"
            || command["ready"] != *ready
            || command["previous"].as_array()?.len() != 2
            || binding::digest(&json!(before)) != plan["before"]
            || preview.body_digest != plan["after"]
            || comments.as_array()?.len() >= 100
            || preview.ticket["labels"]
                .as_array()?
                .iter()
                .any(|s| s == "in-progress")
        {
            return None;
        }
        if let Some(selection) = selection {
            release_selection(preview.ticket, selection, verdict, criteria, &comments)?;
        } else {
            if preview.ticket["state"] != "closed" {
                return None;
            }
            let reasons = preview.ticket["reasons"].as_array_mut()?;
            if reasons.first()? != "closed" {
                return None;
            }
            reasons.remove(0);
            preview.ticket["state"] = json!("open");
            acceptance::restore_accepted(command, 3, &mut preview)?;
        }
        let comment_id = acceptance::verify_comment(command, &receipt, &comments)?;
        let prior = command["previous"].as_array()?;
        for (i, action) in ["comment", "check"].into_iter().enumerate() {
            let id = operation(&prior[i])?;
            let step = self.get(format!("acceptance/{id}")).await?;
            if step
                != json!({"command":{"operation":id,"ready":ready,"plan":plan,"previous":&prior[..i],"action":action},"comment_id":comment_id})
            {
                return None;
            }
        }
        let publication = operation(&verdict["publication"])?;
        let ledger = self.get(format!("publications/{publication}")).await?;
        let published = &ledger["command"];
        let id = ledger["comment_id"].as_u64()?;
        let actual = self
            .get(format!("repos/{repo}/issues/comments/{id}"))
            .await?;
        for file in published["files"].as_array()? {
            if !matches!(file["role"].as_str()?, "candidate" | "baseline")
                || !clowder_protocol::is_valid_sha256_hex(file["sha256"].as_str()?)
            {
                return None;
            }
        }
        publication::verified(published, &ledger, &actual)?;
        operation(&verdict["proof_request"])?;
        operation(&verdict["check_request"])?;
        if verdict["comment"] != actual
            || published["operation"] != publication
            || (selection.is_none()
                && ["claim_request", "push_request", "ticket_digest"]
                    .iter()
                    .any(|k| published[*k] != verdict[*k] || verdict[*k].is_null()))
            || [
                "task_id",
                "attempt_id",
                "target",
                "actor",
                "actor_id",
                "pull",
                "proof_request",
                "draft_request",
                "check_request",
            ]
            .iter()
            .any(|key| published[*key] != verdict[*key] || verdict[*key].is_null())
        {
            return None;
        }
        let report = proof::archived(published, version, &plan["criteria"])?;
        let (expected, rows) = acceptance::acceptance_comment(verdict, &version.head, &report)?;
        if plan["comment"] != expected {
            return None;
        }
        Some(
            json!({"digest":binding::digest(&json!([receipt, ledger, actual])),
            "rows":rows,"acceptance":format!("https://github.com/{repo}/issues/{number}#issuecomment-{comment_id}"),
            "report":actual["url"],"pull":verdict["pull"]["url"]}),
        )
    }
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

#[test]
fn worktree_release_requires_matching_merged_tree_and_successful_main_run() {
    let sha = json!("d".repeat(40));
    let target =
        json!({"repo_id":99,"base_sha":"a".repeat(40),"head":"b".repeat(40),"tree":"c".repeat(40)});
    let ready = json!({"verdict":{"target":target,"body":"Closes #42"},"ci":{"title":"demo","checks":[{"run":12}]}});
    let commit = json!({"repo_id":99,"sha":sha,"tree":target["tree"],"parents":[target["base_sha"]],"title":"demo","body":"Closes #42","main":sha,"on_main":true});
    let job = json!({"repo_id":99,"sha":sha,"tree":target["tree"],"branch":"main","event":"push","workflow":"ci","job":"check","run":13,"attempt":1,"result":"success"});
    let verified = |c: &Value, j: &Value| release_commit(&ready, &sha, &sha, c, j).is_some();
    assert!(verified(&commit, &job));
    for (key, value) in [
        ("tree", json!("e".repeat(40))),
        ("parents", json!([])),
        ("on_main", json!(false)),
        ("body", json!("other")),
    ] {
        let mut changed = commit.clone();
        changed[key] = value;
        assert!(!verified(&changed, &job));
    }
    for (key, value) in [
        ("run", json!(12)),
        ("result", json!("failure")),
        ("sha", target["head"].clone()),
    ] {
        let mut changed = job.clone();
        changed[key] = value;
        assert!(!verified(&commit, &changed));
    }
}
