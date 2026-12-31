//! Draft publication is a separate, one-shot effect on the claim sandbox.
use super::*;
use crate::db::development::Phase;
use clowder_protocol::{PushAction, PushRequest, PushResult};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    bound_request: String,
    claim_request: String,
    original: Option<String>,
}

pub(in crate::server::ticket) struct DraftPending {
    pub(super) login: i64,
    pub(super) task: DevelopmentTask,
    pub(super) command: Value,
    pub(super) expires: Instant,
}

impl Trial {
    pub(super) fn preview_draft_action(
        &self,
        login: i64,
        task: &DevelopmentTask,
        command: Value,
    ) -> Option<String> {
        let mut previews = self.drafts.lock().ok()?;
        previews.retain(|_, v| v.expires > Instant::now());
        if previews.len() >= 32
            || previews
                .values()
                .any(|v| v.command["operation"] == command["operation"])
        {
            return None;
        }
        let key = auth::generate_token();
        previews.insert(
            key.clone(),
            DraftPending {
                login,
                task: task.clone(),
                command,
                expires: Instant::now() + Duration::from_secs(120),
            },
        );
        Some(key)
    }

    pub(super) async fn draft_state(
        &self,
        state: &AppState,
        task: &DevelopmentTask,
        p: &WorktreePermit,
        generation: u64,
        operation: &str,
    ) -> Option<(Value, Value)> {
        let (command, current, _, _) = self
            .draft_snapshot(state, task, p, generation, operation, &[])
            .await?;
        Some((command, current))
    }

    pub(super) async fn verified_pushes(
        &self,
        state: &AppState,
        task: &DevelopmentTask,
        p: &WorktreePermit,
        generation: u64,
    ) -> Option<Vec<crate::db::development::PushEntry>> {
        let b = &task.target.binding;
        let owner = self.registration.account_id;
        let tasks = state.store.development_tasks();
        let pushes = tasks.pushes(owner, task).ok()?;
        let push = pushes.last()?;
        let intent = &push.intent;
        if intent.permit != *self.registration.candidate_push_v1.as_ref()?
            || intent.task_id != task.task_id
            || intent.attempt_id != task.attempt_id
            || intent.authority != b.authority_revision
            || intent.generation != b.generation
            || intent.base != b.base
            || intent.version.head != b.head
            || intent.version.tree != b.tree
            || intent.version.manifest != b.manifest
            || intent.operation_id != push.request_id
            || push.report.as_ref()?.result != PushResult::Pushed
        {
            return None;
        }
        let probe = || WorktreeProbe {
            request_id: auth::generate_token(),
            permit: p.clone(),
            generation,
        };
        if state.targets.inspect_worktree(probe()).await.ok()? != intent.version {
            return None;
        }
        let remote = state
            .targets
            .candidate_push(PushRequest {
                probe: probe(),
                intent: push.intent.clone(),
                action: PushAction::Lookup,
            })
            .await
            .ok()?;
        if remote.report != push.report || remote.observed?.head.as_ref() != Some(&b.head) {
            return None;
        }
        Some(pushes)
    }

    pub(super) async fn draft_snapshot(
        &self,
        state: &AppState,
        task: &DevelopmentTask,
        p: &WorktreePermit,
        generation: u64,
        operation: &str,
        steps: &[Value],
    ) -> Option<(Value, Value, Preview, Option<u64>)> {
        let claim = task.claim.as_ref()?;
        let b = &task.target.binding;
        let t = &task.target.ticket;
        let owner = self.registration.account_id;
        let tasks = state.store.development_tasks();
        let pushes = self.verified_pushes(state, task, p, generation).await?;
        let push = pushes.last()?;
        let (_, preview, accepted) = self.claim_snapshot(task, steps).await?;
        let parent = &preview.ticket["parent"];
        if parent["state"] != "open" {
            return None;
        }
        let target = json!({"repo":claim.repo,"repo_id":t.repository_id,"number":t.number,"issue_id":t.ticket_id,
            "branch":b.branch,"base":"main","base_sha":b.base,"head":b.head,"tree":b.tree,"parents":[b.base]});
        let mut current = self
            .get(format!("repos/{}/draft-target/{}", claim.repo, t.number))
            .await?;
        if current["target"] != target {
            return None;
        }
        let count = preview.ticket["acceptance"].as_array()?.len();
        let (kind, _) = b.branch.split_once('/')?;
        let title = format!("{kind}: 提交第 {} 号任务的候选改动", t.number);
        // Reconstruct creation from its own push, not the candidate now on
        // the branch. Both pushes must belong to this task and attempt.
        let draft = tasks.draft(owner, task).ok()?;
        let pushed = |id: &Value| {
            pushes.iter().find(|entry| {
                id == &entry.request_id
                    && entry
                        .report
                        .as_ref()
                        .is_some_and(|r| r.result == PushResult::Pushed)
            })
        };
        let initial = match &draft {
            Some(record) => pushed(&record.intent["push_request"])?,
            None => push,
        };
        let first = &initial.intent.version;
        let body = body(t.number, parent["number"].as_u64()?, &first.head, count)?;
        let command = json!({"operation":operation,"actor":claim.actor,"actor_id":claim.actor_id,
            "task_id":task.task_id,"attempt_id":task.attempt_id,"claim_request":claim.request_id,
            "push_request":push.request_id,"target":target,"ticket_digest":preview.proof_digest(),
            "parent":parent["number"],"parent_id":parent["issue_id"],"draft":true,"title":title,"body":body});
        if let Some(record) = draft {
            let mut creation = command.clone();
            creation["push_request"] = json!(initial.request_id);
            creation["target"]["head"] = json!(first.head);
            creation["target"]["tree"] = json!(first.tree);
            if creation != record.intent {
                return None;
            }
        }
        // Replay only attributed edits, in order. An unconfirmed edit may
        // be observed for this version but cannot unlock the next push.
        let mut edits = tasks.verdict_history(owner, task).ok()?;
        if let Some(latest) = tasks.verdict(owner, task).ok()?
            && edits.last() != Some(&latest)
        {
            if latest["target"] != target || latest["push_request"] != push.request_id {
                return None;
            }
            edits.push(latest);
        }
        let mut before = &command["body"];
        for edit in &edits {
            let id = edit["operation"].as_str()?;
            let version = &pushed(&edit["push_request"])?.intent.version;
            let mut reviewed = target.clone();
            reviewed["head"] = json!(version.head);
            reviewed["tree"] = json!(version.tree);
            if !self.registration.claim_sandbox.as_ref()?.review_verdict
                || edit["draft_request"] != operation
                || edit["before"] != *before
                || edit["target"] != reviewed
                || edit["pull"] != current["pulls"][0]["created"]
                || self.get(format!("verdicts/{id}")).await? != *edit
            {
                return None;
            }
            before = &edit["body"];
        }
        if !edits.is_empty() {
            if current["pulls"][0]["body"] != *before {
                return None;
            }
            current["pulls"][0]["body"] = command["body"].clone();
        }
        Some((command, current, preview, accepted))
    }

    pub(super) async fn draft(
        &self,
        state: &AppState,
        login: i64,
        input: &super::Input,
        task: &DevelopmentTask,
        p: &WorktreePermit,
        draft: &Input,
    ) -> Option<Value> {
        let owner = self.registration.account_id;
        let tasks = state.store.development_tasks();
        let b = &task.target.binding;
        let claim = task.claim.as_ref()?;
        let sandbox = self.registration.claim_sandbox.as_ref()?;
        if !sandbox.draft_pr
            || sandbox.actor != claim.actor
            || sandbox.actor_id != claim.actor_id
            || sandbox.number != input.number
            || sandbox.issue_id != task.target.ticket.ticket_id
            || claim.repo != input.repo
            || draft.bound_request != claim.bound_request
            || draft.claim_request != claim.request_id
        {
            return None;
        }
        let mut view = json!({"request_id":input.request_id,"repo":input.repo,"number":input.number,
            "task_id":task.task_id,"revision":input.revision,"bound_request":claim.bound_request,
            "claim_request":claim.request_id,"actor":claim.actor,"base":b.base,"branch":b.branch});
        let valid = || {
            tasks.check_root(owner, p).ok()?;
            state
                .store
                .is_login_session_valid(login, auth::now_unix_secs())
                .ok()?
                .then_some(())
        };
        let prior = tasks.draft(owner, task).ok()?;
        let (record, prior, reply) = if input.action == Action::History {
            let Some(prior) = prior else {
                if draft.original.is_some() {
                    return None;
                }
                valid()?;
                view["empty"] = json!(true);
                return Some(view);
            };
            if draft
                .original
                .as_ref()
                .is_some_and(|s| s != &prior.request_id)
            {
                return None;
            }
            (task.clone(), prior, None)
        } else {
            if !task.check_ready()
                || self.authority != b.authority_revision
                || draft.original.is_some()
                || prior.is_some()
                || tasks.by_request(owner, &input.request_id).ok()?.is_some()
            {
                return None;
            }
            let pending = if let Some(key) = &input.confirmation {
                Some(self.drafts.lock().ok()?.remove(key)?)
            } else {
                None
            };
            let (command, current) = self
                .draft_state(state, task, p, b.generation, &input.request_id)
                .await?;
            if current != json!({"target":command["target"],"pulls":[]}) {
                return None;
            }
            let Some(preview) = pending else {
                valid()?;
                if tasks.current(owner, &task.task_id).ok()?? != *task
                    || !state
                        .targets
                        .is_generation_current(&p.environment_id, b.generation)
                {
                    return None;
                }
                view["original"] = json!(input.request_id);
                view["draft"] = json!({"head":b.head,"tree":b.tree,"title":command["title"],"body":command["body"]});
                view["confirmation"] = json!(self.preview_draft_action(login, task, command)?);
                return Some(view);
            };
            if preview.login != login || preview.task != *task || preview.command != command {
                return None;
            }
            let record = state.targets.with_generation_current(
                &p.environment_id,
                b.generation,
                || {
                    if preview.expires <= Instant::now() {
                        return None;
                    }
                    tasks
                        .begin_draft(owner, login, task, &input.request_id, &command)
                        .ok()
                },
            )??;
            let reply = Self::read_json(
                self.client
                    .post("http://trial.invalid/drafts")
                    .json(&command),
            )
            .await;
            (
                record,
                tasks.draft(owner, task).ok()??,
                Some(reply.unwrap_or(Value::Null)),
            )
        };
        view["original"] = json!(prior.request_id);
        let observed = async {
            let generation = state.presence.current_generation(&p.environment_id)?;
            if reply.is_some() && generation != b.generation {
                return None;
            }
            if input.action == Action::History
                && let Some(ready) = tasks.ready(owner, &record).ok()?
            {
                let verdict = &ready["verdict"];
                if verdict["draft_request"] != prior.request_id
                    || prior.report.as_ref()? != &verdict["pull"]
                {
                    return None;
                }
                self.confirmed_transition(state, login, &record, p, generation, &ready)
                    .await?;
                return prior.report;
            }
            let receipt = self.get(format!("drafts/{}", prior.request_id)).await?;
            if reply.is_some_and(|r| r != receipt) {
                return None;
            }
            let (command, current) = self
                .draft_state(state, &record, p, generation, &prior.request_id)
                .await?;
            let created = verified(&prior.intent, &receipt, &current, &command["target"])?;
            state
                .targets
                .with_generation_current(&p.environment_id, generation, || {
                    if let Some(saved) = prior.report {
                        if saved != created || tasks.current(owner, &task.task_id).ok()?? != record
                        {
                            return None;
                        }
                    } else {
                        if record.request_id != prior.request_id || record.phase != Phase::Unknown {
                            return None;
                        }
                        tasks.confirm_draft(owner, login, &record, &created).ok()?;
                    }
                    Some(created)
                })?
        }
        .await;
        valid()?;
        if let Some(created) = observed {
            if input.action == Action::History {
                let mut creation = prior.intent;
                creation["created"] = created.clone();
                view["creation"] = creation;
            }
            view["created"] = created;
        }
        Some(view)
    }
}

// The ledger proves attribution. The complete PR set proves uniqueness,
// current contents and draft state independently of that receipt.
pub(super) fn verified(
    command: &Value,
    receipt: &Value,
    current: &Value,
    live: &Value,
) -> Option<Value> {
    let target = &command["target"];
    let repo = target["repo"].as_str()?;
    let created = &receipt["created"];
    let number = created["number"].as_u64()?;
    let id = created["id"].as_u64()?;
    let url = format!("https://github.com/{repo}/pull/{number}");
    if !(1..=9_007_199_254_740_991).contains(&number)
        || target["number"] == number
        || command["parent"] == number
        || id == 0
        || target["issue_id"] == id
        || command["parent_id"].as_str()?.parse::<u64>().ok()? == id
        || created != &json!({"number":number,"id":id,"url":url})
    {
        return None;
    }
    let mut expected = command.clone();
    expected["created"] = created.clone();
    if receipt != &expected {
        return None;
    }
    // The caller independently verifies the live target against the push
    // (or the delivered verdict). Only the two candidate fields can move.
    if target["head"] != live["head"] {
        for key in ["head", "tree"] {
            expected["target"][key] = json!(live[key].as_str()?);
        }
    }
    expected["state"] = json!("open");
    (live == &expected["target"] && current == &json!({"target":live,"pulls":[expected]}))
        .then(|| created.clone())
}

#[test]
fn draft_pr_requires_the_only_open_pull_and_exact_operation_before_returning_its_url() {
    let command = json!({"operation":"one","target":{"repo":"demo/client","number":42,"issue_id":542,
        "base":"main","base_sha":"a","head":"b","tree":"c","parents":["a"]},
        "body":"original","parent":3,"parent_id":"503","task_id":"task","attempt_id":"first","actor_id":9,"draft":true});
    let created = json!({"number":73,"id":573,"url":"https://github.com/demo/client/pull/73"});
    let mut receipt = command.clone();
    receipt["created"] = created.clone();
    let mut pull = receipt.clone();
    pull["state"] = json!("open");
    let current = json!({"target":command["target"],"pulls":[pull]});
    let original =
        |receipt: &Value, pr: &Value| verified(&command, receipt, pr, &command["target"]);
    assert_eq!(original(&receipt, &current), Some(created.clone()));
    let mut revised = current.clone();
    let mut pushed = command["target"].clone();
    pushed["head"] = json!("d");
    pushed["tree"] = json!("e");
    revised["target"] = pushed.clone();
    assert!(verified(&command, &receipt, &revised, &pushed).is_none());
    revised["pulls"][0]["target"] = pushed.clone();
    assert!(original(&receipt, &revised).is_none());
    assert_eq!(
        verified(&command, &receipt, &revised, &pushed),
        Some(created)
    );
    for key in ["repo", "branch", "base_sha", "parents"] {
        let mut other = revised.clone();
        other["target"][key] = json!("elsewhere");
        other["pulls"][0]["target"] = other["target"].clone();
        assert!(
            verified(&command, &receipt, &other, &other["target"]).is_none(),
            "{key}"
        );
    }
    for key in ["created", "attempt_id", "body", "target"] {
        let mut other = revised.clone();
        other["pulls"][0][key] = Value::Null;
        assert!(
            verified(&command, &receipt, &other, &pushed).is_none(),
            "{key}"
        );
    }
    for key in [
        "operation",
        "body",
        "target",
        "attempt_id",
        "actor_id",
        "draft",
        "created",
    ] {
        let mut other = receipt.clone();
        other[key] = Value::Null;
        assert!(original(&other, &current).is_none(), "{key}");
    }
    for key in ["parents", "base_sha", "head", "tree"] {
        let mut other = current.clone();
        other["target"][key] = Value::Null;
        assert!(original(&receipt, &other).is_none(), "{key}");
    }
    for key in ["state", "actor_id", "operation", "draft", "target", "body"] {
        let mut other = current.clone();
        other["pulls"][0][key] = Value::Null;
        assert!(original(&receipt, &other).is_none(), "{key}");
    }
    let mut duplicate = current.clone();
    duplicate["pulls"] = json!([pull, pull]);
    assert!(original(&receipt, &duplicate).is_none());
    for (key, bad) in [
        ("number", json!(3)),
        ("id", json!(542)),
        ("id", json!(503)),
        ("url", json!("https://github.com/demo/other/pull/73")),
    ] {
        let mut changed = receipt.clone();
        let mut remote = current.clone();
        remote["pulls"][0]["created"][key] = bad.clone();
        changed["created"][key] = bad;
        assert!(original(&changed, &remote).is_none(), "{key}");
    }
}

#[test]
fn draft_pr_template_only_closes_the_ticket_and_leaves_acceptance_unverified() {
    let text = body(42, 3, &"a".repeat(40), 2).unwrap();
    assert!(text.contains("Spec: #3\n- Closes #42"));
    assert_eq!(text.matches("Closes").count(), 1);
    assert!(text.contains("| AC02 | BLOCKED |"));
    assert!(!text.contains("PASS"));
    assert!(text.contains("| AC | 创稿时结果 | 创稿时证据 |"));
    assert!(text.contains("创稿时尚无验收报告"));
    assert!(text.contains("创稿时尚无独立评审结论。"));
    for pending in ["待核实", "待补充", "不可合并"] {
        assert!(!text.contains(pending), "{pending}");
    }
    for heading in [
        "## 概述",
        "## 验收标准",
        "## 证据",
        "## 行为验证报告",
        "## 执行信息（Agent 工具 / 模型）",
        "## 关联 spec / ticket",
        "## 评审",
        "## 合并风险",
    ] {
        assert!(text.contains(heading), "{heading}");
    }
    assert!(body(42, 42, &"a".repeat(40), 1).is_none());
    let url = "https://github.com/demo/client/pull/73#issuecomment-71";
    let command = json!({"before":text,"target":{"head":"a".repeat(40)},"comment":{"url":url}});
    let reviewed = reviewed_body(&command, "工程质量 FAIL").unwrap();
    let (prefix, suffix) = text.split_once("创稿时尚无独立评审结论。").unwrap();
    let section = reviewed
        .strip_prefix(prefix)
        .unwrap()
        .strip_suffix(suffix)
        .unwrap();
    assert!(section.contains(&"a".repeat(40)) && section.contains(url));
    assert!(section.contains("工程质量 FAIL") && !section.contains("PASS"));
    assert!(reviewed_body(&command, &"x".repeat(65536)).is_none());
    let mut legacy = command;
    legacy["before"] = json!("待独立评审规格符合度和工程质量。");
    assert!(reviewed_body(&legacy, "工程质量 FAIL").is_none());
}

const UNREVIEWED: &str = "创稿时尚无独立评审结论。";

pub(super) fn body(number: i64, parent: u64, head: &str, count: usize) -> Option<String> {
    // Neither ticket prose nor arbitrary commit text may provide closing keywords.
    if parent == number as u64 || parent == 0 || count == 0 {
        return None;
    }
    let rows = (1..=count)
        .map(|i| format!("| AC{i:02} | BLOCKED | 创稿时尚无验收结论 |"))
        .collect::<Vec<_>>()
        .join("\n");
    let text = format!(
        "## 概述

本次改动对应第 {number} 号任务，候选提交 `{head}`。

## 验收标准

| AC | 创稿时结果 | 创稿时证据 |
|---|---|---|
{rows}

## 证据

创稿时未附检查命令、退出码与统计。

## 行为验证报告

创稿时尚无验收报告。保存评审结论后，可从「评审」中的报告核对逐项结果、检查记录与证据。

## 执行信息（Agent 工具 / 模型）

| 步骤 | Agent 工具 | 模型 | 说明 |
|---|---|---|---|
| 实现 / 开发 | 未知 | 未知 | 创稿时未记录 |

## 关联 spec / ticket

- Spec: #{parent}
- Closes #{number}

## 评审

{UNREVIEWED}

## 合并风险

主干或候选变化后须重新核实。转 Ready、本票验收和合并各需单独确认。"
    );
    (text.len() <= 65536).then_some(text)
}

pub(super) fn reviewed_body(command: &Value, section: &str) -> Option<String> {
    let before = command["before"].as_str()?;
    let head = command["target"]["head"].as_str()?;
    let url = command["comment"]["url"].as_str()?;
    let review = format!("候选提交 `{head}` · [已发布的验收报告与逐项证据]({url})\n\n{section}");
    let body = before.replacen(UNREVIEWED, &review, 1);
    (body.len() <= 65536 && body != before).then_some(body)
}
