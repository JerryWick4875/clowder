//! Only reviewed summaries and digests can leave the browser. A proof is
//! always tied to a specific check, independently of its Git tree.
use super::*;
use clowder_protocol::{CheckResult, WorktreeProbe};
use serde::{Deserialize, Serialize};
use std::time::Instant;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Attachment {
    sha256: String,
    confirmed: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    result: Verdict,
    action: String,
    expected: String,
    actual: String,
    evidence: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum Verdict {
    Pass,
    Fail,
    #[default]
    Blocked,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct CiEvidence {
    trigger: String,
    run: String,
    baseline: String,
    new_workflow: bool,
    negative: String,
    negative_result: Verdict,
}

impl CiEvidence {
    fn evaluate(&self, repo: &str, gaps: &mut Vec<&'static str>) -> Option<Verdict> {
        let prefix = format!("https://github.com/{repo}/actions/runs/");
        let run_id = |text: &str| {
            let digits = text.strip_prefix(&prefix).unwrap_or(text);
            let id = digits.parse::<u64>().ok()?;
            (id > 0 && digits == id.to_string()).then_some(id)
        };
        let mut current = None;
        if self.run.is_empty() {
            gaps.push("本次运行");
        } else {
            current = Some(run_id(&self.run)?);
        }
        if self.baseline.is_empty() {
            if !self.new_workflow {
                gaps.push("基线运行或新增工作流说明");
            }
        } else if self.new_workflow || Some(run_id(&self.baseline)?) == current {
            return None;
        }
        if !(safe(&self.negative)
            && (matches!(self.trigger.as_str(), "workflow_dispatch" | "pull_request")
                || safe(&self.trigger)))
        {
            return None;
        }
        if self.trigger.is_empty() {
            gaps.push("触发方式");
        }
        if self.negative.is_empty() {
            gaps.push("负向用例和实际拦截结果");
        }
        Some(self.negative_result)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    kind: String,
    verifier: String,
    environment: String,
    data: String,
    summary: String,
    command: String,
    boundary: String,
    #[serde(default)]
    boundary_result: Verdict,
    ci: Option<CiEvidence>,
    waiver: String,
    before: String,
    after: String,
    baseline: Option<Attachment>,
    candidate: Option<Attachment>,
    items: Vec<Item>,
}

// This is an allowlist for plain text, not a log sanitizer. The owner must
// still review the full draft before saving it.
fn safe(text: &str) -> bool {
    text.len() <= 480
        && text.trim() == text
        && text.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || ('\u{4e00}'..='\u{9fff}').contains(&c)
                || " ，。！？、：（）「」.-".contains(c)
        })
        && !text.contains("..")
        && !text
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|s| s.len() > 20)
        && !text
            .split(|c: char| !c.is_ascii_digit())
            .any(|s| s.len() > 6)
        && ![
            "password", "token", "secret", "bearer", "cookie", "apikey", "密码", "密钥", "口令",
            "凭据", "令牌", ".env",
        ]
        .iter()
        .any(|term| text.to_ascii_lowercase().contains(term))
}

impl Draft {
    fn evaluate(&self, repo: &str, criteria: usize, check_passed: bool) -> Option<Value> {
        let waived = match self.kind.as_str() {
            "docs" | "internal" => true,
            "ui" | "api" | "cli" | "ci" => false,
            _ => return None,
        };
        let fields = [
            &self.verifier,
            &self.environment,
            &self.data,
            &self.summary,
            &self.boundary,
            &self.waiver,
            &self.before,
            &self.after,
        ];
        let files = [&self.baseline, &self.candidate];
        if !matches!(
            self.command.as_str(),
            "" | "just check"
                | "cargo test --locked -p clowder-server"
                | "cargo test --locked -p clowder-daemon"
                | "npm test --workspace @clowder/web"
        ) || !fields.iter().all(|s| safe(s))
            || self.items.len() != criteria
            || criteria == 0
            || (!waived && !self.waiver.is_empty())
            || (waived
                && (!self.before.is_empty()
                    || !self.after.is_empty()
                    || files.iter().any(|f| f.is_some())))
            || files.iter().flat_map(|f| f.as_ref()).any(|file| {
                file.sha256.len() != 64
                    || !file
                        .sha256
                        .bytes()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            })
        {
            return None;
        }
        let mut gaps = Vec::new();
        for (field, value) in [
            ("验证人或工具", &self.verifier),
            ("改动摘要", &self.summary),
            ("复现命令", &self.command),
            ("边界检查", &self.boundary),
        ] {
            if value.is_empty() {
                gaps.push(field);
            }
        }
        if waived {
            if self.waiver.is_empty() {
                gaps.push("免验理由");
            }
        } else {
            if self.environment.is_empty() || self.data.is_empty() {
                gaps.push("验证环境和数据");
            }
            if self.before.is_empty() || self.after.is_empty() {
                gaps.push("前后对照");
            }
            if self.kind == "ui" && files.iter().any(|f| f.is_none()) {
                gaps.push("前后截图");
            }
            if files.iter().flat_map(|f| f.as_ref()).any(|f| !f.confirmed) {
                gaps.push("附件脱敏确认");
            }
        }
        let negative = match (self.kind.as_str(), &self.ci) {
            ("ci", Some(ci)) => ci.evaluate(repo, &mut gaps)?,
            ("ci", None) => {
                gaps.push("CI 运行和负向用例");
                Verdict::Blocked
            }
            (_, Some(_)) => return None,
            (_, None) => Verdict::Pass,
        };
        let mut results = Vec::new();
        let mut missing = false;
        for item in &self.items {
            let fields = [&item.action, &item.expected, &item.actual, &item.evidence];
            if !fields.iter().all(|s| safe(s)) {
                return None;
            }
            let blank = fields.iter().any(|s| s.is_empty());
            missing |= blank;
            results.push(
                if item.result == Verdict::Pass && (blank || !gaps.is_empty()) {
                    Verdict::Blocked
                } else {
                    item.result
                },
            );
        }
        if missing {
            gaps.push("逐项操作、预期、实际和证据");
        }
        let mut verdicts = results
            .iter()
            .copied()
            .chain([self.boundary_result, negative]);
        let complete =
            gaps.is_empty() && check_passed && verdicts.clone().all(|s| s == Verdict::Pass);
        let overall = if !check_passed || verdicts.any(|s| s == Verdict::Fail) {
            Verdict::Fail
        } else if complete && files.iter().all(|f| f.is_none()) {
            Verdict::Pass
        } else {
            Verdict::Blocked
        };
        Some(
            json!({"draft":self, "results":results, "gaps":gaps, "complete":complete, "overall":overall}),
        )
    }
}

// Publish only the reviewed summary fields. Never interpolate GitHub ticket
// prose, free-form logs or browser markup into a comment.
pub(super) fn publication(
    repo: &str,
    proof: &Value,
    operation: &str,
    saved: &str,
) -> Option<(String, Vec<Value>)> {
    use std::fmt::Write;
    let d: Draft = serde_json::from_value(proof["draft"].clone()).ok()?;
    let evaluated = d.evaluate(repo, proof["criteria"].as_array()?.len(), true)?;
    if evaluated["complete"] != true || evaluated["results"] != proof["results"] {
        return None;
    }
    let c = &proof["check"];
    let report = &c["report"];
    let mut body = format!(
        "## 验收报告 · {}\n\n发布 {operation} · 草稿 {saved}\n\n",
        d.kind
    );
    writeln!(
        body,
        "- 仓库 `{repo}` · 分支 `{}` · 基线 `{}`",
        proof["branch"].as_str()?,
        proof["base"].as_str()?
    )
    .ok()?;
    for (label, field) in [
        ("提交", "head"),
        ("代码树", "tree"),
        ("清单摘要", "manifest"),
        ("检查", "request_id"),
    ] {
        writeln!(body, "- {label} `{}`", c[field].as_str()?).ok()?;
    }
    writeln!(
        body,
        "- just check · 退出码 0 · 耗时 {} ms",
        report["elapsed_ms"]
    )
    .ok()?;
    for s in report["summary"]["suites"].as_array()? {
        writeln!(
            body,
            "- {} · {} 通过 · {} 失败 · {} 忽略",
            s["unit"].as_str()?,
            s["passed"],
            s["failed"],
            s["ignored"]
        )
        .ok()?;
    }
    for (label, text) in [
        ("改动摘要", &d.summary),
        ("验证人或工具与模型", &d.verifier),
        ("环境", &d.environment),
        ("数据与清理", &d.data),
        ("复现命令", &d.command),
        ("变更前", &d.before),
        ("变更后", &d.after),
        ("免验理由", &d.waiver),
        ("关键边界 · PASS", &d.boundary),
    ] {
        if !text.is_empty() {
            writeln!(body, "- {label}　{text}").ok()?;
        }
    }
    if let Some(ci) = d.ci {
        let baseline = if ci.new_workflow {
            "新增工作流"
        } else {
            &ci.baseline
        };
        writeln!(
            body,
            "- CI · {} · 本次 {} · 基线 {baseline}\n- 负向用例 · PASS　{}",
            ci.trigger, ci.run, ci.negative
        )
        .ok()?;
    }
    for (index, i) in d.items.iter().enumerate() {
        writeln!(
            body,
            "\n### AC{:02} · PASS\n\n- 操作　{}\n- 预期　{}\n- 实际　{}\n- 证据　{}",
            index + 1,
            i.action,
            i.expected,
            i.actual,
            i.evidence
        )
        .ok()?;
    }
    let mut files = Vec::new();
    for (role, attachment) in [("baseline", d.baseline), ("candidate", d.candidate)] {
        if let Some(file) = attachment {
            files.push(json!({"role":role,"sha256":file.sha256}));
        }
    }
    body.push_str("\n本次草稿仅提交证据，评论和附件须另行回读核对。");
    (body.len() <= 64000).then_some((body, files))
}

// External delivery has a published report, not a local proof row. Read the
// fields that may vary, then use the same evaluator and renderer as publication.
// Only a byte-for-byte round trip can establish the structure and verdicts.
pub(super) fn archived(
    published: &Value,
    version: &clowder_protocol::WorktreeVersion,
    criteria: &Value,
) -> Option<Value> {
    let body = published["body"].as_str()?;
    let files = published["files"].as_array()?;
    let mut sections = body.split("\n### AC");
    let header = sections.next()?;
    let field = |text: &str, label: &str| {
        let prefix = format!("- {label}　");
        text.lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .unwrap_or_default()
            .to_owned()
    };
    // The caller independently verified the publication ledger, uploaded
    // files and linked comment. The round trip also requires the exact roles.
    let attachment = |role: &str| {
        let file = files.iter().find(|f| f["role"] == role)?;
        Some(Attachment {
            sha256: file["sha256"].as_str()?.to_owned(),
            confirmed: true,
        })
    };
    let kind = header.lines().next()?.strip_prefix("## 验收报告 · ")?;
    let ci = if kind == "ci" {
        let line = header.lines().find_map(|s| s.strip_prefix("- CI · "))?;
        let (trigger, runs) = line.split_once(" · 本次 ")?;
        let (run, baseline) = runs.split_once(" · 基线 ")?;
        let new_workflow = baseline == "新增工作流";
        Some(CiEvidence {
            trigger: trigger.into(),
            run: run.into(),
            baseline: if new_workflow {
                String::new()
            } else {
                baseline.into()
            },
            new_workflow,
            negative: field(header, "负向用例 · PASS"),
            negative_result: Verdict::Pass,
        })
    } else {
        None
    };
    let draft = Draft {
        kind: kind.into(),
        summary: field(header, "改动摘要"),
        verifier: field(header, "验证人或工具与模型"),
        environment: field(header, "环境"),
        data: field(header, "数据与清理"),
        command: field(header, "复现命令"),
        before: field(header, "变更前"),
        after: field(header, "变更后"),
        waiver: field(header, "免验理由"),
        boundary: field(header, "关键边界 · PASS"),
        boundary_result: Verdict::Pass,
        ci,
        baseline: attachment("baseline"),
        candidate: attachment("candidate"),
        items: sections
            .map(|section| Item {
                result: Verdict::Pass,
                action: field(section, "操作"),
                expected: field(section, "预期"),
                actual: field(section, "实际"),
                evidence: field(section, "证据"),
            })
            .collect(),
    };
    let target = &published["target"];
    let proof = json!({
        "branch":target["branch"],"base":target["base_sha"],
        "criteria":criteria,"draft":draft,"results":vec![Verdict::Pass;criteria.as_array()?.len()],
        "check":{"request_id":published["check_request"],"head":version.head,"tree":version.tree,
            "manifest":version.manifest,"report":published_check(header)?}
    });
    let (rendered, attachments) = publication(
        target["repo"].as_str()?,
        &proof,
        published["operation"].as_str()?,
        published["proof_request"].as_str()?,
    )?;
    (rendered == body && files == attachments.as_slice()).then_some(proof)
}

// Publication includes elapsed time and suite counts, never timestamps.
fn published_check(header: &str) -> Option<Value> {
    let elapsed = header
        .lines()
        .find_map(|s| s.strip_prefix("- just check · 退出码 0 · 耗时 "))?
        .strip_suffix(" ms")?
        .parse::<u64>()
        .ok()?;
    let mut suites = Vec::<clowder_protocol::Suite>::new();
    for line in header.lines() {
        let Some((unit, counts)) = line.strip_prefix("- ").and_then(|s| s.split_once(" · "))
        else {
            continue;
        };
        if clowder_protocol::check_steps(unit).is_empty() {
            continue;
        }
        let (passed, ignored) = counts.split_once(" 通过 · 0 失败 · ")?;
        let passed = passed.parse().ok()?;
        if passed == 0 || suites.iter().any(|s| s.unit == unit) {
            return None;
        }
        suites.push(clowder_protocol::Suite {
            unit: unit.into(),
            passed,
            failed: 0,
            ignored: ignored.strip_suffix(" 忽略")?.parse().ok()?,
        });
    }
    (!suites.is_empty()).then(|| json!({"elapsed_ms":elapsed,"summary":{"suites":suites}}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::server) struct Input {
    target: candidate::Input,
    check_request: String,
    operation: Operation,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Lookup,
    Archive,
    Inspect {
        digest: String,
        previous: Option<String>,
        draft: Box<Draft>,
    },
    Confirm {
        confirmation: String,
    },
}

pub(super) struct Pending {
    login: i64,
    view: Value,
    expires: Instant,
}

pub(in crate::server) async fn handle(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    trial: Option<Extension<Arc<Trial>>>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<StrictJson<Input>>, JsonRejection>,
) -> Response {
    let denied = || error_response(StatusCode::FORBIDDEN, "forbidden");
    let (Some(Extension(trial)), Some(browser)) = (trial, context.browser()) else {
        return denied();
    };
    let Ok(StrictJson(input)) = invalid_json(payload) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let Some(trial) = trial.select(input.target.number) else {
        return denied();
    };
    let registration = &trial.registration;
    if !registration.proof_drafts
        || !matches!(browser.transport, Transport::Https)
        || context.account_id != registration.account_id
        || context.username != registration.username
    {
        return denied();
    }
    if let Err(error) = require_browser_mutation(&headers, &uri, &context) {
        return error;
    }
    let t = &input.target;
    if t.revision != trial.revision || t.repo != registration.repo {
        return denied();
    }
    if uri.query().is_some()
        || !(1..=9_007_199_254_740_991).contains(&t.number)
        || [&t.request_id, &t.bound_request, &input.check_request]
            .iter()
            .any(|s| {
                !clowder_protocol::is_valid_chat_request_id(s) || clowder_github::contains_secret(s)
            })
    {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let Ok(_slot) = trial.permits.try_acquire() else {
        return rate_limited(1);
    };
    match tokio::time::timeout(
        Duration::from_secs(21),
        trial.proof(&state, browser.session_id, input),
    )
    .await
    {
        Ok(Some(response)) => response,
        _ => error_response(StatusCode::CONFLICT, "unverified"),
    }
}

impl Trial {
    async fn proof(&self, state: &AppState, login: i64, input: Input) -> Option<Response> {
        let t = &input.target;
        let owner = self.registration.account_id;
        let db = state.store.development_tasks();
        let p = self.registration.binding.as_ref()?;
        let current = || self.candidate_binding(state, p, login, t);
        let expected = current()?;
        let task = &expected.0;
        let check = db
            .checks(owner, task)
            .ok()?
            .into_iter()
            .find(|c| c.request_id == input.check_request)?;
        let report = check.report?;
        if report.result != CheckResult::Finished || !report.valid() {
            return None;
        }
        let mut view = json!({"repo":t.repo,"number":t.number,"revision":t.revision,"task_id":t.task_id,
            "bound_request":t.bound_request,"request_id":t.request_id,"check_request":check.request_id,
            "head":check.head,"tree":check.tree,"manifest":check.manifest});
        let reply = |view| ([(header::CACHE_CONTROL, "no-store")], Json(view)).into_response();
        if matches!(input.operation, Operation::Archive) {
            let prior = db.by_request(owner, &check.request_id).ok()??;
            let saved = db.proof(owner, &prior).ok()?;
            view["archive"] = json!(saved);
            return (current()? == expected).then(|| reply(view));
        }
        if task.request_id != check.request_id {
            return None;
        }
        // A failed recheck also consumes the preview. A transient mismatch
        // must not leave a confirmation available for a later attempt.
        let confirmation = if let Operation::Confirm { confirmation } = &input.operation {
            Some(self.proofs.lock().ok()?.remove(confirmation)?)
        } else {
            None
        };
        let preview = if task.claim.is_some() {
            self.claim_readback(task).await?.1
        } else {
            self.registration
                .preview(t.number as u64, |path| self.get(path))
                .await?
        };
        let ticket = &preview.ticket;
        let criteria = ticket["acceptance"].as_array()?;
        if ticket["issue_id"].as_str()?.parse::<i64>().ok()? != task.target.ticket.ticket_id
            || ticket["state"] != "open"
            || !(1..=20).contains(&criteria.len())
            || criteria
                .iter()
                .any(|c| c.as_str().is_none_or(|s| s.len() > 1024))
        {
            return None;
        }
        let b = &task.target.binding;
        let version = state
            .targets
            .inspect_worktree(WorktreeProbe {
                request_id: auth::generate_token(),
                generation: b.generation,
                permit: p.clone(),
            })
            .await
            .ok()?;
        if version.head != check.head
            || version.tree != check.tree
            || version.manifest != check.manifest
        {
            return None;
        }
        let finish = || {
            if current()? != expected {
                return None;
            }
            let saved = db.proof(owner, task).ok()?;
            let prior = saved.as_ref().map(|(id, _)| id.as_str());
            let fingerprint = preview.proof_digest();
            view["criteria"] = json!(criteria);
            view["previous"] = json!(prior);
            view["digest"] = json!(fingerprint);
            match input.operation {
                Operation::Archive => return None,
                Operation::Lookup => {
                    if let Some((_, proof)) = saved {
                        if proof["digest"] == fingerprint {
                            view["proof"] = proof;
                        } else {
                            view["expired"] = json!(true);
                        }
                    }
                }
                Operation::Inspect {
                    digest,
                    previous,
                    draft,
                } => {
                    if digest != fingerprint
                        || prior != previous.as_deref()
                        || db.by_request(owner, &t.request_id).ok()?.is_some()
                    {
                        return None;
                    }
                    let Some(mut proof) = draft.evaluate(
                        &self.registration.repo,
                        criteria.len(),
                        report.exit_code == Some(0),
                    ) else {
                        return Some(error_response(StatusCode::BAD_REQUEST, "invalid_proof"));
                    };
                    proof["criteria"] = json!(criteria);
                    proof["digest"] = json!(fingerprint);
                    proof["owner"] = json!(self.registration.username);
                    proof["branch"] = json!(b.branch);
                    proof["base"] = json!(b.base);
                    proof["check"] = json!({
                        "request_id":check.request_id, "head":check.head,
                        "tree":check.tree, "manifest":check.manifest,"report":report,
                    });
                    let mut pending = self.proofs.lock().ok()?;
                    pending.retain(|_, p| p.expires > Instant::now());
                    if pending.len() >= 32
                        || pending
                            .values()
                            .any(|p| p.view["request_id"] == t.request_id)
                    {
                        return None;
                    }
                    let key = auth::generate_token();
                    view["proof"] = proof;
                    pending.insert(
                        key.clone(),
                        Pending {
                            login,
                            view: view.clone(),
                            expires: Instant::now() + Duration::from_secs(120),
                        },
                    );
                    view["confirmation"] = json!(key);
                }
                Operation::Confirm { .. } => {
                    let mut pending = confirmation?;
                    let proof = pending.view.as_object_mut()?.remove("proof")?;
                    if pending.login != login
                        || pending.expires <= Instant::now()
                        || pending.view != view
                    {
                        return None;
                    }
                    db.save_proof(owner, login, task, &t.request_id, prior, &proof)
                        .ok()?;
                    view["proof"] = proof;
                    view["previous"] = json!(t.request_id);
                }
            }
            Some(reply(view))
        };
        state
            .targets
            .with_generation_current(&b.environment_id, b.generation, finish)?
    }
}
#[test]
fn evidence_requires_the_exact_criteria_and_redacted_attachments_before_handoff() {
    let mut input = json!({
        "kind":"ui", "environment":"Linux Chromium", "data":"隔离测试账号",
        "verifier":"本人", "summary":"切换对话后草稿可见", "boundary":"空输入可切换", "boundary_result":"PASS",
        "before":"草稿丢失", "after":"草稿保留", "command":"npm test --workspace @clowder/web", "waiver":"",
        "items":[{"result":"PASS", "action":"切换", "expected":"保留", "actual":"保留", "evidence":"截图一和二"}],
        "baseline":{"sha256":"a".repeat(64),"confirmed":true},
        "candidate":{"sha256":"b".repeat(64),"confirmed":true}
    });
    let evaluate = |v: &Value| {
        let draft: Draft = serde_json::from_value(v.clone()).ok()?;
        draft.evaluate("demo/client", 1, true)
    };
    let ready = evaluate(&input).unwrap();
    assert_eq!(ready["complete"], true);
    assert_eq!(ready["overall"], "BLOCKED");
    for (field, value) in [
        ("candidate", Value::Null),
        ("before", json!("")),
        ("command", json!("")),
    ] {
        let mut missing = input.clone();
        missing[field] = value;
        let report = evaluate(&missing).unwrap();
        assert_eq!(report["complete"], false);
        assert_eq!(report["results"][0], "BLOCKED");
    }
    input["baseline"]["confirmed"] = json!(false);
    assert_eq!(evaluate(&input).unwrap()["complete"], false);
    input["command"] = json!("cat /private");
    assert!(evaluate(&input).is_none());
    input["command"] = json!("just check");
    input["kind"] = json!("docs");
    input["baseline"] = Value::Null;
    input["candidate"] = Value::Null;
    input["before"] = json!("");
    input["after"] = json!("");
    assert_eq!(evaluate(&input).unwrap()["complete"], false);
    input["waiver"] = json!("只修正文档");
    assert_eq!(evaluate(&input).unwrap()["overall"], "PASS");
    input["items"][0]["result"] = json!("FAIL");
    assert_eq!(evaluate(&input).unwrap()["overall"], "FAIL");
    input["items"][0]["result"] = json!("BLOCKED");
    assert_eq!(evaluate(&input).unwrap()["overall"], "BLOCKED");
    input["items"] = json!([]);
    assert!(evaluate(&input).is_none());
}

#[cfg(test)]
fn api_proof() -> Value {
    json!({
        "kind":"api", "environment":"Linux", "data":"隔离测试账号",
        "verifier":"本人", "summary":"保存草稿", "boundary":"断网重试", "boundary_result":"PASS",
        "before":"草稿丢失", "after":"草稿保留", "command":"just check", "waiver":"",
        "items":[{"result":"PASS", "action":"保存", "expected":"保留", "actual":"保留", "evidence":"回读一致"}]
    })
}

#[cfg(test)]
fn report(input: &Value) -> Option<Value> {
    let draft: Draft = serde_json::from_value(input.clone()).ok()?;
    draft.evaluate("demo/client", 1, true)
}

#[test]
fn boundary_status_is_required_and_failure_takes_priority_over_missing_evidence() {
    let mut input = api_proof();
    input.as_object_mut().unwrap().remove("boundary_result");
    assert_eq!(report(&input).unwrap()["overall"], "BLOCKED");
    for status in ["PASS", "BLOCKED", "FAIL"] {
        input["boundary_result"] = json!(status);
        let proof = report(&input).unwrap();
        assert_eq!(proof["overall"], status);
        assert_eq!(proof["complete"], status == "PASS");
    }
    input["after"] = json!("");
    assert_eq!(report(&input).unwrap()["overall"], "FAIL");
    input["boundary_result"] = json!("other");
    assert!(report(&input).is_none());
}

#[test]
fn ci_requires_local_runs_trigger_and_negative_check() {
    let mut input = api_proof();
    input["kind"] = json!("ci");
    input.as_object_mut().unwrap().remove("boundary_result");
    assert_eq!(report(&input).unwrap()["overall"], "BLOCKED");
    input["boundary_result"] = json!("PASS");
    assert_eq!(report(&input).unwrap()["overall"], "BLOCKED");
    input["ci"] = json!({
        "run":"https://github.com/demo/client/actions/runs/123456789", "baseline":"123456788",
        "trigger":"workflow_dispatch","negative":"无权限变更被拦截","negative_result":"PASS"
    });
    assert_eq!(report(&input).unwrap()["overall"], "PASS");
    for field in ["run", "baseline", "trigger", "negative", "negative_result"] {
        let mut incomplete = input.clone();
        incomplete["ci"].as_object_mut().unwrap().remove(field);
        let proof = report(&incomplete).unwrap();
        assert_eq!(proof["overall"], "BLOCKED");
        assert_eq!(proof["complete"], false);
    }
    for run in [
        "0",
        "0123",
        "18446744073709551616",
        "123456788",
        "https://github.com/demo/other/actions/runs/123456789",
        "https://github.com/demo/client/actions/runs/123456789?q=1",
    ] {
        let mut invalid = input.clone();
        invalid["ci"]["run"] = json!(run);
        assert!(report(&invalid).is_none(), "{run}");
    }
    input["ci"]["run"] = json!("123456789");
    input["ci"]["baseline"] = json!("");
    input["ci"]["new_workflow"] = json!(true);
    input["before"] = json!("新增行为，无变更前对照");
    assert_eq!(report(&input).unwrap()["overall"], "PASS");
    input["ci"]["negative_result"] = json!("FAIL");
    assert_eq!(report(&input).unwrap()["overall"], "FAIL");
    input["kind"] = json!("api");
    assert!(report(&input).is_none());
    input["ci"] = Value::Null;
    input["after"] = json!("123456789");
    assert!(report(&input).is_none());
}

#[test]
fn release_requires_a_complete_canonical_publication_for_each_item() {
    let version = clowder_protocol::WorktreeVersion {
        head: "a".repeat(40),
        tree: "b".repeat(40),
        manifest: "c".repeat(64),
    };
    let repo = "demo/client";
    let target = json!({"repo":repo,"branch":"clowder-99-42","base_sha":"d".repeat(40)});
    let mut draft = api_proof();
    draft["items"].as_array_mut().unwrap().push(json!({
        "result":"PASS","action":"切换","expected":"独立","actual":"仍然保留","evidence":"核对新会话"
    }));
    let criteria = json!(["AC01", "AC02"]);
    let render = |draft: &Value| {
        let proof = json!({"draft":draft,"results":["PASS","PASS"],"criteria":criteria,
            "branch":target["branch"],"base":target["base_sha"],
            "check":{"request_id":"check","head":version.head,"tree":version.tree,"manifest":version.manifest,
            "report":{"elapsed_ms":42,"summary":{"suites":[{"unit":"apps/server","passed":1,"failed":0,"ignored":0}]}}}});
        let (body, files) = publication(repo, &proof, "publish", "saved").unwrap();
        json!({"body":body,"files":files,"target":target,"operation":"publish","proof_request":"saved","check_request":"check"})
    };
    let read = |p: &Value| archived(p, &version, &criteria);
    let mut published = render(&draft);
    let loaded = read(&published).unwrap();
    assert_eq!(loaded["draft"]["items"], draft["items"]);
    let original = published["body"].as_str().unwrap().to_owned();
    for (part, other) in [
        ("demo/client", "demo/other"),
        ("clowder-99-42", "clowder-99-43"),
        ("基线", "其他"),
        ("报告 · api", "报告 · 后端"),
        ("报告 · api", "报告 · ui"),
        ("报告 · api", "报告 · ci"),
        ("apps/server", "server"),
        ("0 失败", "1 失败"),
        ("1 通过", "0 通过"),
        ("边界 · PASS", "边界 · FAIL"),
        ("- 实际　仍然保留", "- 实际　"),
        ("- 操作　切换", ""),
        ("- 预期　独立", "- 预期　"),
        ("- 证据　核对新会话", "- 证据　"),
        ("### AC02", "### AC01"),
    ] {
        assert!(original.contains(part));
        published["body"] = json!(original.replace(part, other));
        assert!(read(&published).is_none(), "{part}");
    }
    published["body"] = json!(
        original
            .replace("- 证据　核对新会话", "")
            .replace("- 证据　回读一致", "- 证据　回读一致\n- 证据　核对新会话")
    );
    assert!(read(&published).is_none());
    draft["kind"] = json!("ui");
    for field in ["baseline", "candidate"] {
        draft[field] = json!({"sha256":"f".repeat(64),"confirmed":true});
    }
    let mut ui = render(&draft);
    assert!(read(&ui).is_some());
    ui["files"].as_array_mut().unwrap().pop();
    assert!(read(&ui).is_none());
    draft["kind"] = json!("ci");
    draft["ci"] = json!({"run":"12","baseline":"11","trigger":"pull_request","negative":"拒绝","negative_result":"PASS"});
    assert!(read(&render(&draft)).is_some());
}
