//! Issue creation is only available on the credential-free Unix sandbox.
use super::*;
use crate::db::development::{ClaimEffect, Step, reports::Report};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    task_id: String,
    claim_request: String,
    operation: Operation,
}

#[derive(serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Inspect {
        draft: Draft,
    },
    Create {
        confirmation: String,
        approval: Value,
    },
    Lookup {
        original: Option<String>,
    },
}

pub(in crate::server::ticket) struct Preview {
    login: i64,
    task: DevelopmentTask,
    approval: Value,
    expires: Instant,
}

impl Trial {
    pub(super) async fn report(
        &self,
        state: &AppState,
        login: i64,
        input: &Input,
        request: &Request,
    ) -> Option<Response> {
        let owner = self.registration.account_id;
        let db = state.store.development_tasks();
        let p = self.registration.binding.as_ref()?;
        db.check_root(owner, p).ok()?;
        let task = db.for_ticket(owner, p.repo_id, input.number).ok()??;
        let claim = task.claim.as_ref()?;
        let b = &task.target.binding;
        let mock = self.registration.claim_sandbox.as_ref()?;
        if mock.actor != claim.actor
            || mock.actor_id != claim.actor_id
            || mock.issue_id != task.target.ticket.ticket_id
            || claim.repo != input.repo
            || task.task_id != request.task_id
            || claim.request_id != request.claim_request
            || task.step != Step::Claim(ClaimEffect::Comment)
            || b.session_id != p.session_id
            || b.environment_id != p.environment_id
            || b.instance_id != p.instance_id
            || b.directory != p.directory
            || b.system_account != p.system_account
            || b.branch != p.branch
            || b.worktree != p.directories[1]
            || b.git_dir != p.directories[2]
            || b.common_dir != p.directories[3]
        {
            return None;
        }
        let valid = || {
            state
                .store
                .is_login_session_valid(login, auth::now_unix_secs())
                .ok()?
                .then_some(())
        };
        let mut view = json!({"repo":input.repo,"number":input.number,"request_id":input.request_id,
            "revision":input.revision,"task_id":task.task_id,"claim_request":claim.request_id,"actor":claim.actor});
        let (record, reply) = if let Operation::Lookup { original } = &request.operation {
            let Some(prior) = db.report(owner, &task, original.as_deref()).ok()? else {
                if original.is_some() {
                    return None;
                }
                valid()?;
                view["empty"] = json!(true);
                return Some(Json(view).into_response());
            };
            if prior.task.claim.as_ref() != Some(claim)
                || prior.task.target.ticket != task.target.ticket
            {
                return None;
            }
            (prior, None)
        } else {
            if task.phase != Phase::Confirmed || b.authority_revision != self.authority {
                return None;
            }
            self.readback(&task).await?;
            valid()?;
            if let Operation::Inspect { draft } = &request.operation {
                let Some(issue) = draft.issue(&input.repo, input.number) else {
                    return Some(error_response(StatusCode::BAD_REQUEST, "invalid_summary"));
                };
                if !state
                    .targets
                    .is_generation_current(&b.environment_id, b.generation)
                    || db.by_request(owner, &input.request_id).ok()?.is_some()
                {
                    return None;
                }
                let mut pending = self.report_previews.lock().ok()?;
                pending.retain(|_, c| c.expires > Instant::now());
                if pending.len() >= 32
                    || pending
                        .values()
                        .any(|c| c.approval["request_id"] == input.request_id)
                {
                    return None;
                }
                let key = auth::generate_token();
                view["issue"] = issue;
                pending.insert(
                    key.clone(),
                    Preview {
                        login,
                        task: task.clone(),
                        approval: view.clone(),
                        expires: Instant::now() + Duration::from_secs(120),
                    },
                );
                view["confirmation"] = json!(key);
                return Some(Json(view).into_response());
            }
            let Operation::Create {
                confirmation,
                approval,
            } = &request.operation
            else {
                return None;
            };
            let preview = self.report_previews.lock().ok()?.remove(confirmation)?;
            if preview.login != login
                || preview.task != task
                || &preview.approval != approval
                || approval["request_id"] != input.request_id
            {
                return None;
            }
            let record = state.targets.with_generation_current(
                &b.environment_id,
                b.generation,
                || {
                    if preview.expires <= Instant::now() {
                        return None;
                    }
                    db.begin_report(owner, login, &task, &input.request_id, &approval["issue"])
                        .ok()
                },
            )??;
            let command = command(&record)?;
            let reply = Self::read_json(
                self.client
                    .post("http://trial.invalid/reports")
                    .json(&command),
            )
            .await;
            (record, Some(reply.unwrap_or(Value::Null)))
        };
        let verified = self.read_report(&record, reply).await;
        valid()?;
        view["original"] = json!(record.task.request_id);
        view["issue"] = record.report.clone();
        if let Some((number, id)) = verified {
            if record.created.is_none() {
                let save = || db.confirm_report(owner, login, &record, number, id).ok();
                if matches!(request.operation, Operation::Lookup { .. }) {
                    save()?
                } else {
                    state.targets.with_generation_current(
                        &b.environment_id,
                        b.generation,
                        save,
                    )??
                }
            }
            view["created"] = json!(number);
        }
        Some(Json(view).into_response())
    }

    async fn read_report(&self, record: &Report, reply: Option<Value>) -> Option<(u64, u64)> {
        let command = command(record)?;
        self.readback(&record.task).await?;
        let receipt = self
            .get(format!("reports/{}", record.task.request_id))
            .await?;
        if reply.is_some_and(|v| v != receipt) {
            return None;
        }
        let (number, id) = created(&command, &receipt)?;
        if record.created.is_some_and(|saved| saved != (number, id)) {
            return None;
        }
        let issue = self
            .get(format!("repos/{}/issues/{number}", self.registration.repo))
            .await?;
        self.registration
            .check_identity(&|path| self.get(path))
            .await?;
        verify(&command, &receipt, &issue)
    }
}

fn command(record: &Report) -> Option<Value> {
    let task = &record.task;
    let claim = task.claim.as_ref()?;
    let t = &task.target.ticket;
    Some(
        json!({"operation":task.request_id,"repo":claim.repo,"repo_id":t.repository_id,
        "actor":claim.actor,"actor_id":claim.actor_id,"number":t.number,"issue_id":t.ticket_id,
        "task_id":task.task_id,"attempt_id":task.attempt_id,"claim_request":claim.request_id,"issue":record.report}),
    )
}

// Only follow the new issue number after the sandbox has proved that
// this operation (including the source and attempt) created it.
fn created(command: &Value, receipt: &Value) -> Option<(u64, u64)> {
    let number = receipt["created"]["number"].as_u64()?;
    let id = receipt["created"]["id"].as_u64()?;
    let mut expected = command.clone();
    expected["created"] = json!({"number":number,"id":id});
    (number > 0
        && number <= 9_007_199_254_740_991
        && id > 0
        && command["number"] != number
        && command["issue_id"] != id
        && receipt == &expected)
        .then_some((number, id))
}

fn verify(command: &Value, receipt: &Value, issue: &Value) -> Option<(u64, u64)> {
    let repo = command["repo"].as_str()?;
    let (number, id) = created(command, receipt)?;
    let api = format!("https://api.github.com/repos/{repo}");
    let draft = &command["issue"];
    let labels = issue["labels"].as_array()?;
    (issue["number"] == number
        && issue["id"] == id
        && issue["html_url"] == format!("https://github.com/{repo}/issues/{number}")
        && issue["repository_url"] == api
        && issue["url"] == format!("{api}/issues/{number}")
        && issue.get("pull_request").is_none()
        && issue["user"]["login"] == command["actor"]
        && issue["user"]["id"] == command["actor_id"]
        && issue["state"] == "open"
        && issue["assignees"] == json!([])
        && issue["title"] == draft["title"]
        && issue["body"] == draft["body"]
        && labels.len() == 2
        && draft["labels"]
            .as_array()?
            .iter()
            .all(|name| labels.iter().any(|l| &l["name"] == name)))
    .then_some((number, id))
}
#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Bug,
    Question,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    kind: Kind,
    title: String,
    actual: String,
    expected: String,
    impact: String,
    steps: String,
}

impl Draft {
    fn issue(&self, repo: &str, number: i64) -> Option<Value> {
        let Self {
            kind,
            title,
            actual,
            expected,
            impact,
            steps,
        } = self;
        // Only accept short, plain-language summaries. Never interpolate
        // ticket text, workspace paths, logs, attachments or chat history.
        for text in [title, actual, expected, impact, steps] {
            if text.is_empty()
                || text.trim() != text
                || text.chars().count() > 160
                || !text.chars().all(|c| {
                    c.is_ascii_alphanumeric()
                        || ('\u{4e00}'..='\u{9fff}').contains(&c)
                        || " ，。！？、：（）「」".contains(c)
                })
                || text
                    .split(|c: char| !c.is_ascii_alphabetic())
                    .any(|s| s.len() > 20)
                || text
                    .split(|c: char| !c.is_ascii_digit())
                    .any(|s| s.len() > 6)
                || [
                    "password", "token", "secret", "bearer", "cookie", "apikey", "密码", "密钥",
                    "口令", "凭据", "令牌",
                ]
                .iter()
                .any(|term| text.to_ascii_lowercase().contains(term))
            {
                return None;
            }
        }
        if title.chars().count() > 60 {
            return None;
        }
        let (prefix, label, body) = match kind {
            Kind::Bug => (
                "Bug",
                "type:bug",
                format!(
                    "## 期望结果\n\n{expected}\n\n## 验收标准\n\n- [ ] AC01 — {expected}\n\n## 实际结果\n\n{actual}\n\n影响：{impact}\n\n## 复现步骤\n\n1. {steps}\n\n## 环境\n\n- 设备 / OS：未提供\n- 版本 / commit：未提供\n\n## 证据\n\n未附日志或文件。\n\n## 回归测试\n\nNone"
                ),
            ),
            Kind::Question => (
                "Spec",
                "type:spec",
                format!(
                    "## 问题描述\n\n围绕「让用户掌握自己的环境」记录待确认的行为。{actual}\n\n影响：{impact}\n\n复现步骤：{steps}\n\n## 解决方案\n\n待确认。\n\n## 用户故事\n\n作为开发者，我希望{expected}。\n\n## 验收标准\n\n- [ ] AC01 — {expected}\n\n## 实现决策\n\n待确认。\n\n## 测试决策\n\n待确认。\n\n## 不在本次范围\n\n修改来源票。\n\n## 待确认问题\n\n{title}"
                ),
            ),
        };
        let body = format!(
            "{body}\n\n来源：{repo}#{number}\n\n## 执行信息（Agent 工具 / 模型）\n\n| 步骤 | Agent 工具 | 模型 | 说明 |\n|---|---|---|---|\n| 创建 | 维护者 | N/A | 本人确认 |\n| 初步分类与任务拆分 | N/A | N/A | 待分类 |"
        );
        Some(
            json!({"title":format!("[{prefix}] {title}"),"body":body,"labels":[label,"needs-triage"]}),
        )
    }
}

#[test]
fn reports_use_the_selected_template_and_reject_raw_evidence() {
    let mut draft = Draft {
        kind: Kind::Bug,
        title: "草稿丢失".into(),
        actual: "输入消失".into(),
        expected: "保留草稿".into(),
        impact: "需要重新输入".into(),
        steps: "切换会话".into(),
    };
    let bug = draft.issue("demo/client", 42).unwrap();
    assert_eq!(bug["title"], "[Bug] 草稿丢失");
    assert_eq!(bug["labels"], json!(["type:bug", "needs-triage"]));
    let body = bug["body"].as_str().unwrap();
    for part in [
        "## 实际结果",
        "## 复现步骤",
        "切换会话",
        "需要重新输入",
        "demo/client#42",
        "## 回归测试",
    ] {
        assert!(body.contains(part));
    }
    draft.kind = Kind::Question;
    let question = draft.issue("demo/client", 42).unwrap();
    assert_eq!(question["labels"], json!(["type:spec", "needs-triage"]));
    assert!(question["body"].as_str().unwrap().contains("## 待确认问题"));
    for bad in [
        "",
        " raw",
        "/home/example",
        "trace\nerror",
        "a@example.invalid",
        "token=example",
        "github_pat_example",
        "https://demo.invalid",
        "## 标题",
        "密码 123",
    ] {
        draft.steps = bad.into();
        assert!(draft.issue("demo/client", 42).is_none());
    }
}

#[test]
fn only_the_exact_operation_and_matching_new_issue_can_return_a_link() {
    let command = json!({"repo":"demo/client","number":42,"issue_id":582,"actor":"tester","actor_id":9,
        "operation":"one","attempt_id":"here","issue":{"title":"标题","body":"正文","labels":["type:bug","needs-triage"]}});
    let mut receipt = command.clone();
    receipt["created"] = json!({"number":73,"id":173});
    let issue = json!({"number":73,"id":173,"html_url":"https://github.com/demo/client/issues/73",
        "url":"https://api.github.com/repos/demo/client/issues/73",
        "repository_url":"https://api.github.com/repos/demo/client","state":"open","title":"标题","body":"正文",
        "user":{"id":9,"login":"tester"},"assignees":[],"labels":[{"name":"needs-triage"},{"name":"type:bug"}]});
    assert_eq!(verify(&command, &receipt, &issue), Some((73, 173)));
    for key in ["operation", "attempt_id", "actor_id", "repo", "created"] {
        let mut other = receipt.clone();
        other[key] = Value::Null;
        assert!(verify(&command, &other, &issue).is_none(), "{key}");
    }
    for (key, url) in [
        ("url", "https://api.github.com/repos/demo/other/issues/73"),
        ("url", "https://api.github.com/repos/demo/client/issues/74"),
        ("html_url", "https://github.com/demo/client/issues/74"),
        ("repository_url", "https://api.github.com/repos/demo/other"),
    ] {
        let mut other = issue.clone();
        other[key] = json!(url);
        assert!(verify(&command, &receipt, &other).is_none(), "{url}");
    }
    for key in [
        "id",
        "number",
        "url",
        "html_url",
        "repository_url",
        "body",
        "state",
        "user",
        "labels",
        "assignees",
    ] {
        let mut other = issue.clone();
        other[key] = Value::Null;
        assert!(verify(&command, &receipt, &other).is_none(), "{key}");
    }
}
