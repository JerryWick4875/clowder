//! The browser supplies dispositions only. Conclusions and issues always
//! come from the completed independent delegation for this exact candidate.
use super::*;
use serde::{Deserialize, Serialize};
use std::fmt::Write;
pub(super) mod delivery;

pub(super) const FORMAT: &str = "只返回单个 JSON 对象，不加代码围栏。spec（规格符合度）与 quality（工程质量）各填 PASS、FAIL 或 BLOCKED。findings 是数组，无发现填空数组。每项必填 axis（spec 或 quality）、severity（BLOCKER、SUGGESTION 或 NITPICK）、position（相对文件名与行号）、problem、basis、suggestion。各字段用单行纯文本，不含链接、账号、敏感信息或 Markdown。";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Assessment {
    spec: String,
    quality: String,
    findings: Vec<Finding>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Finding {
    axis: String,
    severity: String,
    position: String,
    problem: String,
    basis: String,
    suggestion: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Disposition {
    action: String,
    reason: String,
}

fn plain(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 768
        && text.trim() == text
        && !text.contains("..")
        && !text.contains("//")
        && ![
            "password", "token", "secret", "bearer", "cookie", "apikey", "密码", "密钥", "口令",
            "令牌", ".env",
        ]
        .iter()
        .any(|term| text.to_ascii_lowercase().contains(term))
        && !text.starts_with('/')
        && !clowder_github::contains_secret(text)
        && text.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || ('\u{4e00}'..='\u{9fff}').contains(&c)
                || " ，。！？、：（）「」.-_/:,()".contains(c)
        })
}

impl Assessment {
    fn parse(raw: &str) -> Option<Self> {
        // Serde also permits positional struct values. Check the wire shape
        // before decoding fields, without losing duplicate keys.
        let value = serde_json::from_str::<StrictValue>(raw).ok()?.into_inner();
        let findings = value.as_object()?.get("findings")?.as_array()?;
        if findings.len() > 32 || !findings.iter().all(Value::is_object) {
            return None;
        }
        let a: Self = serde_json::from_value(value).ok()?;
        let valid = |s: &str| matches!(s, "PASS" | "FAIL" | "BLOCKED");
        (valid(&a.spec)
            && valid(&a.quality)
            && a.findings.iter().all(|f| {
                matches!(f.axis.as_str(), "spec" | "quality")
                    && matches!(f.severity.as_str(), "BLOCKER" | "SUGGESTION" | "NITPICK")
                    && [&f.position, &f.problem, &f.basis, &f.suggestion]
                        .into_iter()
                        .all(|s| plain(s))
            }))
        .then_some(a)
    }

    fn message(&self, round: u64, selected: &[usize]) -> Option<String> {
        if selected.is_empty() || !selected.windows(2).all(|w| w[0] < w[1]) {
            return None;
        }
        let mut text = format!("第 {round} 轮审核发现。请只读查看，不执行命令或修改文件。");
        for &number in selected {
            let finding = self.findings.get(number.checked_sub(1)?)?;
            let axis = if finding.axis == "spec" {
                "规格符合度"
            } else {
                "工程质量"
            };
            write!(
                text,
                "\n\n#{number} {axis} · {} · {}\n{}\n依据　{}\n建议　{}",
                finding.severity,
                finding.position,
                finding.problem,
                finding.basis,
                finding.suggestion
            )
            .ok()?;
        }
        Some(text)
    }

    fn section(&self, round: u64, rows: &[Disposition]) -> Option<(String, bool, Vec<usize>)> {
        if round == 0 || self.findings.len() != rows.len() {
            return None;
        }
        let label = if round == 1 { "首轮" } else { "复审" };
        let mut text = format!(
            "第 {round} 轮（{label}） · 独立只读审核\n\n- 规格符合度 {}\n- 工程质量 {}\n",
            self.spec, self.quality
        );
        let mut open = Vec::new();
        let mut pass = self.spec == "PASS" && self.quality == "PASS";
        if !rows.is_empty() {
            text.push_str(
                "\n| # | 级别 | 问题摘要 | 处理 | 理由 / 修订说明 |\n|---|---|---|---|---|\n",
            );
        }
        for (i, (f, d)) in self.findings.iter().zip(rows).enumerate() {
            if !matches!(d.action.as_str(), "已修改" | "拒绝" | "暂不修改") || !plain(&d.reason)
            {
                return None;
            }
            if f.severity == "BLOCKER" {
                if d.action == "拒绝" {
                    return None;
                }
                open.push(i + 1);
                pass = false;
            }
            if d.action == "已修改" {
                pass = false;
            }
            let axis = if f.axis == "spec" { "规格" } else { "工程" };
            writeln!(
                text,
                "| {} | {} | {} · {} · {} | {} | {} |",
                i + 1,
                f.severity,
                axis,
                f.position,
                f.problem,
                d.action,
                d.reason
            )
            .ok()?;
        }
        let unresolved = if open.is_empty() {
            "无".into()
        } else {
            open.iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join("、")
        };
        write!(
            text,
            "\n未解决 BLOCKER {unresolved} · 本轮{}",
            if pass {
                "通过"
            } else {
                "未通过，须复审"
            }
        )
        .ok()?;
        Some((text, pass, open))
    }
}

pub(super) struct Round<'a> {
    pub trial: &'a Trial,
    pub state: &'a AppState,
    pub task: &'a DevelopmentTask,
    pub permit: &'a WorktreePermit,
    pub login: i64,
    pub prior: &'a Value,
}

impl Round<'_> {
    // Rebuild the exact prompt, including the verified report and the
    // original sandbox PR. A matching head alone cannot validate a round.
    async fn current(&self, request: &clowder_protocol::ReviewRequest) -> Option<Value> {
        let t = self.trial;
        let owner = t.registration.account_id;
        let probe = &request.probe;
        let b = &self.task.target.binding;
        let job = request.job.as_ref()?;
        if t.authority != b.authority_revision
            || !self.task.check_ready()
            || !job.valid_for(probe)
            || job.submit.parent_session_id != b.session_id
            || probe.target != *t.registration.review_v1.as_ref()?
            || probe.repo_id != self.permit.repo_id
            || probe.repo != self.permit.repo
            || probe.branch != b.branch
            || probe.version.head != b.head
            || probe.version.tree != b.tree
            || probe.version.manifest != b.manifest
        {
            return None;
        }
        let (publication, prompt, comment) = t
            .review_prompt(
                self.state,
                self.task,
                self.permit,
                probe,
                self.prior["check"].as_str()?,
            )
            .await?;
        if prompt != job.prompt || self.prior["publication"] != publication {
            return None;
        }
        let db = self.state.store.development_tasks();
        let evidence = db.publication(owner, self.task, None).ok()??;
        if evidence.publication["operation"] != publication
            || evidence.publication["proof_request"] != self.prior["proof"]
        {
            return None;
        }
        let mut context = evidence.publication;
        for key in ["body", "files"] {
            context.as_object_mut()?.remove(key)?;
        }
        context["publication"] = json!(publication);
        context["comment"] = comment;
        context["review"] = self.prior["operation"].clone();
        context["round"] = self.prior["round"].clone();
        context["source"] = json!(probe);
        Some(context)
    }

    async fn command(
        &self,
        request: &clowder_protocol::ReviewRequest,
        a: &Assessment,
        rows: &[Disposition],
        operation: &str,
    ) -> Option<Value> {
        let (mut section, pass, open) = a.section(self.prior["round"].as_u64()?, rows)?;
        let mut command = self.current(request).await?;
        let db = self.state.store.development_tasks();
        let owner = self.trial.registration.account_id;
        let draft = db.draft(owner, self.task).ok()??;
        if draft.intent["target"] != command["target"] {
            section.insert_str(0, "本轮核对修订版。概述中的提交为创稿时版本。\n\n");
        }
        // Render from the immutable template. The compare-and-set precondition
        // is the last verified full text preceding this round.
        command["before"] = draft.intent["body"].clone();
        let body = draft::reviewed_body(&command, &section)?;
        if let Some(previous) = db
            .verdict_history(owner, self.task)
            .ok()?
            .into_iter()
            .rev()
            .find(|v| v["review"] != self.prior["operation"])
        {
            command["before"] = previous["body"].clone();
        }
        command["operation"] = json!(operation);
        command["body"] = json!(body);
        command["rows"] = json!(rows);
        command["open"] = json!(open);
        command["passed"] = json!(pass);
        Some(command)
    }

    pub(super) async fn handle(
        &self,
        input: &super::Input,
        dispositions: Option<&[Disposition]>,
        mut view: Value,
    ) -> Option<Value> {
        let prior = self.prior;
        let t = self.trial;
        let owner = t.registration.account_id;
        let db = self.state.store.development_tasks();
        let task = self.task;
        let login = self.login;
        let request: clowder_protocol::ReviewRequest =
            serde_json::from_value(prior["request"].clone()).ok()?;
        let probe = &request.probe;
        let target = &probe.target;
        let generation = task.target.binding.generation;
        let current = || {
            self.state
                .targets
                .is_generation_current_locked(&self.permit.environment_id, generation)
                && self
                    .state
                    .targets
                    .is_generation_current_locked(&target.environment_id, probe.generation)
        };
        let history = input.action == Action::History;
        view["round"] = prior["round"].clone();
        view["proof_request"] = prior["proof"].clone();
        view["publication"] = prior["publication"].clone();
        view["status"] = json!("invalid");
        let Some(a) = prior["answer"].as_str().and_then(Assessment::parse) else {
            return history.then_some(view);
        };
        if let Some(selection) = &input.review.as_ref()?.delivery {
            return self.deliver(input, selection, &request, &a, view).await;
        }
        view["assessment"] = json!(a);
        if probe.version.head != task.target.binding.head {
            if !history {
                return None;
            }
            view["status"] = json!("historical");
            if let Some(old) = db
                .verdict_history(owner, task)
                .ok()?
                .into_iter()
                .find(|v| v["review"] == prior["operation"])
            {
                show(&mut view, &old);
            }
            return Some(view);
        }
        let stored = db
            .verdict(owner, task)
            .ok()?
            .filter(|v| v["review"] == prior["operation"]);
        if let Some(v) = &stored {
            show(&mut view, v);
            if t.registration.review_delivery_v1.is_some() {
                view["review_delivery_v1"] = json!(true);
            }
        }
        if t.registration.claim_sandbox.as_ref()?.ready_pr {
            view["ready_pr"] = json!(true);
            let pending = db.ready(owner, task).ok()?;
            if let Some(id) = input.review.as_ref()?.ready.as_deref() {
                let stored = stored?;
                if stored["operation"] != id || pending.is_some() || stored["passed"] != true {
                    return None;
                }
                let preview = if let Some(key) = &input.confirmation {
                    Some(t.drafts.lock().ok()?.remove(key)?)
                } else {
                    None
                };
                let rows: Vec<Disposition> = serde_json::from_value(stored["rows"].clone()).ok()?;
                if self.command(&request, &a, &rows, id).await? != stored {
                    return None;
                }
                return self.promote(input, view, stored, preview, current).await;
            }
            if let Some(id) = &input.review.as_ref()?.squash {
                let command = pending?;
                if command["operation"] != *id || Some(&command["verdict"]) != stored.as_ref() {
                    return None;
                }
                return self.squash(input, view, &command, current).await;
            }
            if let Some(accept) = &input.review.as_ref()?.acceptance {
                let command = pending?;
                if command["operation"] != accept.ready
                    || Some(&command["verdict"]) != stored.as_ref()
                {
                    return None;
                }
                return self.accept(input, view, &command, accept, current).await;
            }
            if history
                && let Some(command) = pending
                && Some(&command["verdict"]) == stored.as_ref()
            {
                return self.observe_ready(view, &command, true).await;
            }
        }
        if history {
            view["status"] = json!("historical");
            if prior["check"] != view["current_check"]
                || !prior["ended"].is_number()
                || !prior["round"].is_number()
                || prior["proof"].as_str().is_none()
            {
                return Some(view);
            }
            let check = db.by_request(owner, prior["check"].as_str()?).ok()??;
            if db
                .proof(owner, &check)
                .ok()?
                .is_none_or(|(id, _)| prior["proof"] != id)
            {
                return Some(view);
            }
            if stored.is_some() {
                view["status"] = json!("unknown");
            }
            if self.current(&request).await.is_some() {
                self.state.targets.with_generation_gate(|| {
                    if !current() {
                        return;
                    }
                    if let Some(command) = stored {
                        if db
                            .confirm_review_write(owner, login, task, target, &command)
                            .is_ok()
                        {
                            view["status"] = json!("saved");
                            view["passed"] = command["passed"].clone();
                        }
                    } else {
                        view["status"] = json!("draft");
                    }
                });
            }
            db.review(
                owner,
                login,
                task,
                target,
                Some(prior["operation"].as_str()?),
            )
            .ok()??;
            return Some(view);
        }

        if stored.is_some()
            || !prior["ended"].is_number()
            || prior["check"] != view["current_check"]
            || db.by_request(owner, &input.request_id).ok()?.is_some()
        {
            return None;
        }
        let preview = if let Some(key) = &input.confirmation {
            Some(t.drafts.lock().ok()?.remove(key)?)
        } else {
            None
        };
        let rows = dispositions?;
        let command = self.command(&request, &a, rows, &input.request_id).await?;
        show(&mut view, &command);
        let Some(preview) = preview else {
            return self.state.targets.with_generation_gate(|| {
                if !current() || db.review(owner, login, task, target, None).ok()?? != *prior {
                    return None;
                }
                view["status"] = json!("preview");
                view["confirmation"] = json!(t.preview_draft_action(login, task, command)?);
                Some(view)
            });
        };
        if preview.command != command || preview.login != login || preview.task != *task {
            return None;
        }
        self.state.targets.with_generation_gate(|| {
            if preview.expires <= Instant::now() || !current() {
                return None;
            }
            db.reserve_review_write(owner, login, task, target, &command)
                .ok()
        })?;
        view["status"] = json!("unknown");
        let reply = Trial::read_json(
            t.client
                .post("http://trial.invalid/verdicts")
                .json(&command),
        )
        .await;
        if reply.as_ref() == Some(&command) && self.current(&request).await.is_some() {
            self.state.targets.with_generation_gate(|| {
                if !current() {
                    return None;
                }
                db.confirm_review_write(owner, login, task, target, &command)
                    .ok()
            })?;
            view["status"] = json!("saved");
            view["passed"] = command["passed"].clone();
        }
        db.review(owner, login, task, target, None).ok()??;
        Some(view)
    }
}

fn show(view: &mut Value, command: &Value) {
    view["verdict"] = json!({"operation":command["operation"],"pull":command["pull"],
        "rows":command["rows"],"open":command["open"],"body":command["body"]});
}

#[test]
fn review_verdict_requires_both_axes_and_keeps_every_blocker_open() {
    let valid = json!({"spec":"PASS","quality":"PASS","findings":[]});
    let parse = |v: &Value| Assessment::parse(&v.to_string());
    for field in ["spec", "quality", "findings"] {
        let mut missing = valid.clone();
        missing.as_object_mut().unwrap().remove(field);
        assert!(parse(&missing).is_none());
    }
    // Serde can also decode a struct positionally. Neither wire object
    // is valid without explicit field names.
    let positional = json!(["PASS", "PASS", []]);
    let finding = json!({"spec":"PASS","quality":"PASS",
        "findings":[["quality","NITPICK","lib.rs:1","措辞","AC02","精简"]]});
    assert_eq!(
        [parse(&positional).is_some(), parse(&finding).is_some()],
        [false, false]
    );
    assert!(
        Assessment::parse(r#"{"spec":"FAIL","spec":"PASS","quality":"PASS","findings":[]}"#)
            .is_none()
    );
    let mut input = valid;
    let decide = |v: &Value, rows: Value| {
        parse(v)?.section(2, &serde_json::from_value::<Vec<Disposition>>(rows).ok()?)
    };
    let (section, pass, _) = decide(&input, json!([])).unwrap();
    assert!(pass && section.contains("复审"));
    input["quality"] = json!("FAIL");
    assert!(!decide(&input, json!([])).unwrap().1);
    input["quality"] = json!("PASS");
    input["findings"] = json!([{"axis":"quality","severity":"BLOCKER","position":"src/lib.rs:1",
        "problem":"重试写入","basis":"AC02","suggestion":"按原号查询"}]);
    assert!(decide(&input, json!([])).is_none());
    let row = |action: &str| json!([{"action":action,"reason":"交回修订"}]);
    assert!(decide(&input, row("拒绝")).is_none());
    let (body, pass, open) = decide(&input, row("暂不修改")).unwrap();
    assert!(!pass && body.contains("重试写入") && body.contains("交回修订"));
    assert_eq!(open, [1]);
    input["findings"][0]["severity"] = json!("SUGGESTION");
    assert!(!decide(&input, row("已修改")).unwrap().1);
    assert!(decide(&input, row("暂不修改")).unwrap().1);
    input["findings"][0]["problem"] = json!("Closes #3");
    assert!(parse(&input).is_none());
}

#[test]
fn review_delivery_previews_only_selected_numbered_findings() {
    let input = json!({"spec":"PASS","quality":"FAIL","findings":[
        {"axis":"quality","severity":"BLOCKER","position":"lib.rs:1","problem":"重复发送","basis":"AC01","suggestion":"查询"},
        {"axis":"spec","severity":"NITPICK","position":"lib.rs:9","problem":"另一项","basis":"AC02","suggestion":"调整"}]});
    let assessment = Assessment::parse(&input.to_string()).unwrap();
    let select = |numbers: &[usize]| assessment.message(1, numbers);
    let text = select(&[1]).unwrap();
    assert!(text.contains("重复发送") && text.contains("AC01") && !text.contains("另一项"));
    for invalid in [&[][..], &[0], &[3], &[1, 1], &[2, 1]] {
        assert!(select(invalid).is_none());
    }
}
