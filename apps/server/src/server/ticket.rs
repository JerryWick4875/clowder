//! Owner-only GitHub reads. A separate credential-free local sandbox can simulate claims.
use super::*;
pub(super) mod binding;
pub(super) mod candidate;
pub(super) mod check;
mod delivery;
pub(super) mod proof;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::{IsTerminal, Read};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicRead {
    isolated_https: bool,
    public_read_v1: bool,
    account_id: i64,
    username: String,
    repo: String,
    repo_id: u64,
}

// Public reads require the exact registered spelling, including in related issues.
// The shared CLI projection also checks the requested number, state and issue kind.
fn public_issue_id(repo: &str, issue: &Value) -> Option<u64> {
    let number = issue["number"].as_u64()?;
    let api = format!("https://api.github.com/repos/{repo}");
    let id = issue["id"].as_u64()?;
    (id > 0
        && issue["repository_url"] == api
        && issue["url"] == format!("{api}/issues/{number}")
        && issue["html_url"] == format!("https://github.com/{repo}/issues/{number}"))
    .then_some(id)
}

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    #[serde(skip)]
    public_read: bool,
    isolated_https: bool,
    #[serde(default)]
    development_patch_v1: bool,
    development_v1: Option<clowder_protocol::DevelopmentScope>,
    batch_v1: Option<Vec<BatchPermit>>,
    #[serde(default)]
    worktree_release_v1: bool,
    task_worktree_v1: Option<clowder_protocol::TaskWorktreePermit>,
    check_recipe: Option<String>,
    #[serde(default)]
    resource_sample_v1: bool,
    review_v1: Option<clowder_protocol::ReviewTarget>,
    review_delivery_v1: Option<clowder_protocol::ThreadOrigin>,
    candidate_commit_v1: Option<clowder_protocol::CommitPermit>,
    candidate_push_v1: Option<clowder_protocol::PushPermit>,
    #[serde(default)]
    proof_drafts: bool,
    account_id: i64,
    username: String,
    repo: String,
    repo_id: u64,
    installation_id: u64,
    identity_sha256: String,
    permissions: Value,
    token: String,
    binding: Option<clowder_protocol::WorktreePermit>,
    claim_sandbox: Option<Sandbox>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Sandbox {
    #[serde(default)]
    handoff: bool,
    #[serde(default)]
    reports: bool,
    #[serde(default)]
    draft_pr: bool,
    #[serde(default)]
    proof_publication: bool,
    #[serde(default)]
    review_verdict: bool,
    #[serde(default)]
    ready_pr: bool,
    #[serde(default)]
    ticket_acceptance: bool,
    #[serde(default)]
    squash_merge: bool,
    spec_acceptance: Option<check::spec::Permit>,
    socket: String,
    actor: String,
    actor_id: u64,
    number: i64,
    issue_id: i64,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct BatchPermit {
    number: i64,
    dependencies: Vec<i64>,
    files: Vec<String>,
}

impl BatchPermit {
    fn valid(items: &[Self], grant: &clowder_protocol::TaskWorktreePermit) -> bool {
        items.len() == grant.tickets.len()
            && items
                .iter()
                .zip(&grant.tickets)
                .all(|(item, &(number, _))| {
                    item.number == number
                        && number <= 9_007_199_254_740_991
                        && item
                            .dependencies
                            .iter()
                            .all(|&n| n != number && items.iter().any(|i| i.number == n))
                        && !item.files.is_empty()
                        && item.files.iter().all(|f| {
                            clowder_protocol::validate_relative_file_path(f, false).is_ok()
                                && !clowder_github::contains_secret(f)
                        })
                })
    }
}

struct Preview {
    ticket: Value,
    can_comment: bool,
    body_digest: String,
    parent_sections: Vec<String>,
    body: String,
}

impl Preview {
    fn proof_digest(&self) -> String {
        // Mandatory test instructions need not be part of the public ticket projection.
        binding::digest(&json!([self.ticket, self.body_digest]))
    }
}

impl Registration {
    fn parse(data: &[u8]) -> Option<Self> {
        let value = serde_json::from_slice::<StrictValue>(data)
            .ok()?
            .into_inner();
        if value.get("public_read_v1").is_some() {
            let public = serde_json::from_value::<PublicRead>(value).ok()?;
            // A separate wire shape excludes every installation and sandbox field.
            let record = Self {
                public_read: public.public_read_v1,
                isolated_https: public.isolated_https,
                account_id: public.account_id,
                username: public.username,
                repo: public.repo,
                repo_id: public.repo_id,
                ..Self::default()
            };
            return (record.public_read && record.valid_target()).then_some(record);
        }
        let record = serde_json::from_value::<Self>(value).ok()?;
        // The trusted issuer pins this installation's exact short-lived grant.
        // GitHub's installation repository list does not name the installation.
        let identity = Sha256::digest(format!("{}:{}", record.installation_id, record.token));
        (record.valid_target()
            && record.review_delivery_v1.as_ref().is_none_or(|origin| {
                origin.valid()
                    && record
                        .claim_sandbox
                        .as_ref()
                        .is_some_and(|s| s.review_verdict)
                    && record
                        .binding
                        .as_ref()
                        .is_some_and(|p| p.uid != 0 && p.session_id != "new")
            })
            && record.review_v1.as_ref().is_none_or(|target| {
                target.valid()
                    && record
                        .claim_sandbox
                        .as_ref()
                        .is_some_and(|s| s.proof_publication)
                    && record
                        .binding
                        .as_ref()
                        .is_some_and(|p| target.environment_id != p.environment_id)
            })
            && (!record.worktree_release_v1
                || record.task_worktree_v1.is_some() && record.batch_v1.is_none())
            && record.batch_v1.as_ref().is_none_or(|items| {
                record
                    .task_worktree_v1
                    .as_ref()
                    .is_some_and(|grant| BatchPermit::valid(items, grant))
            })
            && record.task_worktree_v1.as_ref().is_none_or(|grant| {
                record.binding.as_ref().is_some_and(|p| grant.valid_for(p))
                    && record.review_v1.is_none()
                    && record.development_v1.is_none()
                    && record.candidate_commit_v1.is_none()
                    && record.check_recipe.is_none()
                    && record.claim_sandbox.as_ref().is_some_and(|m| {
                        !m.reports && grant.tickets.first() == Some(&(m.number, m.issue_id))
                    })
            })
            && record.candidate_push_v1.as_ref().is_none_or(|permit| {
                record.candidate_commit_v1.is_some()
                    && record
                        .claim_sandbox
                        .as_ref()
                        .is_some_and(|m| m.number == permit.number)
                    && record
                        .binding
                        .as_ref()
                        .is_some_and(|p| permit.valid_for(&p.branch))
            })
            && record.candidate_commit_v1.as_ref().is_none_or(|permit| {
                permit.valid()
                    && record.claim_sandbox.is_some()
                    && permit
                        .files
                        .iter()
                        .all(|s| !clowder_github::contains_secret(s))
            })
            && (!record.resource_sample_v1
                || record.check_recipe.is_some()
                || record.candidate_push_v1.is_some())
            && (!record.proof_drafts || record.check_recipe.is_some())
            && record
                .check_recipe
                .as_ref()
                .is_none_or(|r| r == clowder_protocol::PROJECT_CHECK && record.binding.is_some())
            && (!record.development_patch_v1 || record.development_v1.is_some())
            && record.development_v1.as_ref().is_none_or(|scope| {
                scope.valid()
                    && record.check_recipe.is_none()
                    && record.candidate_commit_v1.is_none()
                    && record.claim_sandbox.as_ref().is_some_and(|m| !m.reports)
                    && record
                        .binding
                        .as_ref()
                        .is_some_and(|p| p.uid != 0 && p.session_id == "new")
                    && scope
                        .files
                        .iter()
                        .all(|s| !clowder_github::contains_secret(s))
            })
            && record.binding.as_ref().is_none_or(|p| {
                p.valid()
                    && p.repo == record.repo
                    && p.repo_id as u64 == record.repo_id
                    && p.username == record.username
            })
            && record.installation_id > 0
            && if let Some(mock) = &record.claim_sandbox {
                cfg!(target_os = "linux")
                    && record.binding.is_some()
                    && (!mock.handoff || record.candidate_push_v1.is_some())
                    && mock
                        .spec_acceptance
                        .as_ref()
                        .is_none_or(|spec| mock.squash_merge && spec.valid(mock))
                    && (!mock.squash_merge || mock.ticket_acceptance)
                    && (!mock.ticket_acceptance || mock.ready_pr)
                    && (!mock.ready_pr || mock.review_verdict)
                    && (!mock.review_verdict || record.review_v1.is_some())
                    && (!mock.draft_pr || record.candidate_push_v1.is_some())
                    && (!mock.proof_publication || (mock.draft_pr && record.proof_drafts))
                    && record.token.is_empty()
                    && record.identity_sha256.is_empty()
                    && Path::new(&mock.socket).is_absolute()
                    && !mock.socket.contains(char::is_control)
                    && clowder_github::valid_repo(&format!("{}/test", mock.actor))
                    && mock.actor_id > 0
                    && mock.issue_id > 0
                    && mock.number > 0
            } else {
                record.token.starts_with("ghs_")
                    && record.token.len() >= 32
                    && record.token.bytes().all(|b| b.is_ascii_graphic())
                    && record.identity_sha256 == format!("{identity:x}")
            }
            && record.permissions == json!({"issues":"read","metadata":"read"}))
        .then_some(record)
    }

    fn valid_target(&self) -> bool {
        self.isolated_https
            && self.account_id > 0
            && is_valid_username(&self.username)
            && !clowder_github::contains_secret(&self.username)
            && clowder_github::valid_repo(&self.repo)
            && self.repo_id > 0
    }

    fn checked_repo(&self, response: Value) -> Option<()> {
        let [repo] = response["repositories"].as_array()?.as_slice() else {
            return None;
        };
        (response["total_count"] == 1
            && repo["id"] == self.repo_id
            && repo["full_name"] == self.repo)
            .then_some(())
    }

    async fn check_identity<F: Future<Output = Option<Value>>>(
        &self,
        get: &impl Fn(String) -> F,
    ) -> Option<()> {
        if self.public_read {
            let repo = get(format!("repos/{}", self.repo)).await?;
            return (repo["id"] == self.repo_id
                && repo["full_name"] == self.repo
                && repo["private"] == false
                && repo["visibility"] == "public")
                .then_some(());
        }
        const INSTALLATION: &str = "installation/repositories?per_page=1";
        self.checked_repo(get(INSTALLATION.into()).await?)?;
        if let Some(mock) = &self.claim_sandbox {
            let user = get("user".into()).await?;
            if user["id"] != mock.actor_id || user["login"] != mock.actor {
                return None;
            }
        }
        Some(())
    }

    async fn preview<F: Future<Output = Option<Value>>>(
        &self,
        number: u64,
        get: impl Fn(String) -> F,
    ) -> Option<Preview> {
        let sandbox_ticket = if let Some(mock) = &self.claim_sandbox {
            if let Some(grant) = &self.task_worktree_v1 {
                Some(
                    grant
                        .target(self.repo_id as i64, i64::try_from(number).ok()?)?
                        .0,
                )
            } else {
                if number != mock.number as u64 {
                    return None;
                }
                Some(mock.issue_id)
            }
        } else {
            None
        };
        self.read_issue(number, sandbox_ticket, get).await
    }

    async fn read_issue<F: Future<Output = Option<Value>>>(
        &self,
        number: u64,
        sandbox_ticket: Option<i64>,
        get: impl Fn(String) -> F,
    ) -> Option<Preview> {
        self.check_identity(&get).await?;
        let repo = &self.repo;
        let issue =
            |id: u64, suffix: &'static str| get(format!("repos/{repo}/issues/{id}{suffix}"));
        let root = issue(number, "").await?;
        let id = if self.public_read {
            public_issue_id(repo, &root)?
        } else {
            root["id"].as_u64().filter(|id| *id > 0)?
        };
        let (mut ticket, parent, dependencies) =
            clowder_github::read_with_dependencies(repo, number, &root, issue)
                .await
                .ok()?;
        if ticket["reasons"].as_array()?.iter().any(|reason| {
            !matches!(
                reason.as_str().unwrap_or_default(),
                "assigned"
                    | "closed"
                    | "claim_found"
                    | "open_dependency"
                    | "merge_unverified"
                    | "missing_ticket_label"
                    | "missing_ready_label"
                    | "conflicting_labels"
            )
        }) {
            return None;
        }
        let parent = parent?;
        let parent_id = parent["id"].as_u64().filter(|p| *p > 0 && *p != id)?;
        ticket["parent"]["issue_id"] = json!(parent_id.to_string());
        let parent_sections = constraints(parent["body"].as_str()?)?;
        ticket["parent"]["constraints"] = json!(parent_sections.join("\n\n"));
        ticket["issue_id"] = json!(id.to_string());
        if self.public_read {
            delivery::inspect(self, &mut ticket, &root, &parent, &dependencies?, &get).await?;
            if issue(number, "").await? != root {
                return None;
            }
        }
        if self.batch_v1.is_some() || self.public_read {
            ticket["body_digest"] = json!(binding::digest(&root["body"]));
        }
        if let Some(issue_id) = sandbox_ticket {
            if id != issue_id as u64 {
                return None;
            }
            ticket["assignee_ids"] = json!(
                root["assignees"]
                    .as_array()?
                    .iter()
                    .map(|a| a["id"].as_u64())
                    .collect::<Option<Vec<_>>>()?
            );
            ticket["labels"]
                .as_array_mut()?
                .sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        } else if !self.public_read && ticket.to_string().contains(&self.token) {
            return None;
        }
        self.check_identity(&get).await?;
        // github::read requires a short page even after we append the claim.
        Some(Preview {
            ticket,
            parent_sections,
            body_digest: binding::digest(&root["body"]),
            body: root["body"].as_str()?.to_owned(),
            can_comment: root["comments"].as_u64()? < 99,
        })
    }
}

fn constraints(body: &str) -> Option<Vec<String>> {
    let mut sections = Vec::new();
    for heading in [
        "## 验收标准",
        "## 实现决策",
        "## 不在本次范围",
        "## 待确认问题",
    ] {
        let mut lines = body.lines().map(str::trim);
        lines.find(|line| *line == heading)?;
        let section = lines
            .by_ref()
            .take_while(|line| !line.starts_with("## "))
            .collect::<Vec<_>>()
            .join("\n");
        if section.trim().is_empty()
            || clowder_github::contains_secret(&section)
            || body.lines().filter(|line| line.trim() == heading).count() != 1
        {
            return None;
        }
        sections.push(format!("{}\n{}", &heading[3..], section.trim()));
    }
    Some(sections)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    resource_group_v1: [Value; 2],
}

impl Group {
    fn parse(bytes: &[u8]) -> Option<(Registration, Registration)> {
        let StrictJson(group) = serde_json::from_slice::<StrictJson<Self>>(bytes).ok()?;
        let [one, two] = group.resource_group_v1;
        let first = Registration::parse(one.to_string().as_bytes())?;
        let other = Registration::parse(two.to_string().as_bytes())?;
        let a = first.claim_sandbox.as_ref()?;
        let b = other.claim_sandbox.as_ref()?;
        let x = first.binding.as_ref()?;
        let y = other.binding.as_ref()?;
        (first.username == other.username
            && first.account_id == other.account_id
            && first.repo == other.repo
            && first.repo_id == other.repo_id
            && (first.check_recipe.is_some() || first.candidate_push_v1.is_some())
            && (other.check_recipe.is_some() || other.candidate_push_v1.is_some())
            && !a.handoff
            && !b.handoff
            && !a.squash_merge
            && !b.squash_merge
            && a.number != b.number
            && a.issue_id != b.issue_id
            && x.environment_id != y.environment_id
            && x.session_id != y.session_id
            && x.directories[1] != y.directories[1]
            && x.branch != y.branch)
            .then_some((first, other))
    }
}

pub(super) struct Trial {
    other: Option<Arc<Trial>>,
    registration: Registration,
    client: reqwest::Client,
    revision: String,
    permits: Semaphore,
    inspection: tokio::sync::Mutex<()>,
    checks: Mutex<HashMap<String, check::Pending>>,
    proofs: Mutex<HashMap<String, proof::Pending>>,
    authority: u64,
    commits: Mutex<HashMap<String, check::CommitPending>>,
    pushes: Mutex<HashMap<String, check::PushPending>>,
    drafts: Mutex<HashMap<String, check::DraftPending>>,
    report_previews: Mutex<HashMap<String, binding::report::Preview>>,
    batches: Mutex<HashMap<String, binding::batch::Pending>>,
    batch_exit: std::sync::OnceLock<binding::batch::SchedulerExit>,
    releases: Mutex<HashMap<String, binding::release::Pending>>,
    pending: Mutex<HashMap<String, binding::Confirmation>>,
}

impl Trial {
    pub(super) fn start(store: &Store) -> Result<Arc<Self>, CliError> {
        let invalid = || {
            CliError::usage("请从可信本机管道登记隔离 HTTPS 试用库的本人账号和独立的单仓只读身份。")
        };
        let mut bytes = Vec::new();
        if std::io::stdin().is_terminal()
            || std::io::stdin().take(8193).read_to_end(&mut bytes).is_err()
            || bytes.len() > 8192
        {
            return Err(invalid());
        }
        let revision = auth::generate_token();
        if let Some((first, other)) = Group::parse(&bytes) {
            let other = Self::open(store, other, revision.clone(), None)?;
            return Self::open(store, first, revision, Some(other));
        }
        Self::open(
            store,
            Registration::parse(&bytes).ok_or_else(invalid)?,
            revision,
            None,
        )
    }

    // The browser selects a ticket. Only the local registration selects the device.
    fn select(self: &Arc<Self>, number: i64) -> Option<&Arc<Self>> {
        let Some(other) = &self.other else {
            return Some(self);
        };
        if number == 0 || self.registration.claim_sandbox.as_ref()?.number == number {
            Some(self)
        } else {
            (other.registration.claim_sandbox.as_ref()?.number == number).then_some(other)
        }
    }

    fn open(
        store: &Store,
        registration: Registration,
        revision: String,
        other: Option<Arc<Self>>,
    ) -> Result<Arc<Self>, CliError> {
        let invalid = || CliError::usage("无法核实隔离试用登记。");
        let account = store
            .find_account(&registration.username)
            .map_err(|_| invalid())?
            .ok_or_else(invalid)?;
        if account.id != registration.account_id {
            return Err(invalid());
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .user_agent("clowder-server")
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(5));
        let client = if let Some(mock) = &registration.claim_sandbox {
            #[cfg(unix)]
            {
                client.unix_socket(mock.socket.clone())
            }
            #[cfg(not(unix))]
            {
                let _ = mock;
                return Err(invalid());
            }
        } else {
            client.https_only(true)
        }
        .build()
        .map_err(|_| invalid())?;
        Ok(Arc::new(Self {
            registration,
            client,
            revision,
            other,
            permits: Semaphore::new(2),
            inspection: tokio::sync::Mutex::new(()),
            checks: Mutex::default(),
            commits: Mutex::default(),
            pushes: Mutex::default(),
            drafts: Mutex::default(),
            proofs: Mutex::default(),
            authority: OsRng.next_u64().max(1),
            report_previews: Mutex::new(HashMap::new()),
            batches: Mutex::default(),
            batch_exit: Default::default(),
            releases: Mutex::default(),
            pending: Mutex::new(HashMap::new()),
        }))
    }

    async fn get(&self, path: String) -> Option<Value> {
        let request = if self.registration.claim_sandbox.is_some() {
            self.client.get(format!("http://trial.invalid/{path}"))
        } else {
            let request = self.client.get(format!("https://api.github.com/{path}"));
            if self.registration.public_read {
                request
            } else {
                request.bearer_auth(&self.registration.token)
            }
        };
        let summary = self.registration.public_read
            && path.starts_with(&format!("repos/{}/compare/", self.registration.repo));
        Self::read_response(request, summary).await
    }

    async fn read_json(request: reqwest::RequestBuilder) -> Option<Value> {
        Self::read_response(request, false).await
    }

    async fn read_response(
        request: reqwest::RequestBuilder,
        comparison_summary: bool,
    ) -> Option<Value> {
        let mut response = request.send().await.ok()?;
        if response.status() != StatusCode::OK
            || (!comparison_summary && response.headers().contains_key(header::LINK))
        {
            return None;
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if bytes.len() + chunk.len() > 512 * 1024 {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
        Some(
            serde_json::from_slice::<StrictValue>(&bytes)
                .ok()?
                .into_inner(),
        )
    }
}

pub(super) fn account(id: i64, username: &str, trial: Option<Extension<Arc<Trial>>>) -> Value {
    let mut account = json!({"username":username});
    if let Some(Extension(trial)) = trial
        && trial.registration.account_id == id
        && trial.registration.username == username
    {
        account["ticket_trial"] = json!({"repo":trial.registration.repo,"revision":trial.revision});
        if trial.registration.public_read {
            account["ticket_trial"]["public_read_v1"] = json!(true);
        }
        if trial.registration.claim_sandbox.is_some() {
            account["ticket_trial"]["sandbox"] = json!(true);
        }
        if let Some(items) = &trial.registration.batch_v1 {
            account["ticket_trial"]["batch_v1"] =
                json!(items.iter().map(|i| i.number).collect::<Vec<_>>());
        } else if trial.registration.task_worktree_v1.is_some() {
            account["ticket_trial"]["task_worktree_v1"] = json!(true);
            if trial.registration.worktree_release_v1 {
                account["ticket_trial"]["worktree_release_v1"] = json!(true);
            }
        } else if trial.registration.development_v1.is_some() {
            account["ticket_trial"]["development_v1"] = json!(true);
            if trial.registration.development_patch_v1 {
                account["ticket_trial"]["development_patch_v1"] = json!(true);
            }
        } else if trial.registration.binding.is_some() {
            account["ticket_trial"]["binding"] = json!(true);
        }
    }
    account
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    request_id: String,
    revision: String,
    repo: String,
    number: u64,
}

pub(super) async fn preview(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    trial: Option<Extension<Arc<Trial>>>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<StrictJson<Selection>>, JsonRejection>,
) -> Response {
    let (Some(Extension(trial)), Some(browser)) = (trial, context.browser()) else {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    };
    if let Err(error) = require_browser_mutation(&headers, &uri, &context) {
        return error;
    }
    let Ok(StrictJson(selection)) = invalid_json(payload) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let Some(trial) = trial.select(selection.number as i64) else {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    };
    let registration = &trial.registration;
    if !matches!(browser.transport, Transport::Https)
        || registration.account_id != context.account_id
        || registration.username != context.username
        || selection.repo != registration.repo
        || selection.revision != trial.revision
    {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    if !(1..=9_007_199_254_740_991).contains(&selection.number)
        || !clowder_protocol::is_valid_chat_request_id(&selection.request_id)
        || clowder_github::contains_secret(&selection.request_id)
    {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let Ok(_permit) = trial.permits.try_acquire() else {
        return rate_limited(1);
    };
    let read = registration.preview(selection.number, |path| trial.get(path));
    let Ok(Some(Preview { mut ticket, .. })) =
        tokio::time::timeout(Duration::from_secs(15), read).await
    else {
        return error_response(StatusCode::BAD_GATEWAY, "unverified");
    };
    let Ok(Some(current)) = session_from_headers(&state, &headers, Transport::Https) else {
        return error_response(StatusCode::UNAUTHORIZED, "unauthenticated");
    };
    if current.account_id != context.account_id
        || current.username != context.username
        || current.browser().is_none_or(|b| {
            b.session_id != browser.session_id || b.csrf_token != browser.csrf_token
        })
    {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    if registration.binding.is_some() {
        ticket["ticket_digest"] = json!(binding::digest(&ticket));
    }
    ticket["request_id"] = json!(selection.request_id);
    ticket["revision"] = json!(trial.revision);
    Json(ticket).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enrollment() -> Value {
        let token = format!("ghs_{}", auth::generate_token());
        json!({"isolated_https":true,"username":"alice","account_id":1,
            "repo":"demo/client","repo_id":99,"installation_id":17,
            "identity_sha256":format!("{:x}", Sha256::digest(format!("17:{token}"))),
            "permissions":{"issues":"read","metadata":"read"},"token":token})
    }

    #[test]
    fn trial_requires_a_pinned_single_repository_read_identity() {
        let record = enrollment();
        assert!(Registration::parse(record.to_string().as_bytes()).is_some());
        for (field, value) in [
            ("token", enrollment()["token"].clone()),
            ("installation_id", json!(18)),
            ("isolated_https", json!(false)),
            ("repo", json!("demo/../other")),
            ("repo_id", json!(0)),
            ("permissions", json!({"issues":"write","metadata":"read"})),
            (
                "permissions",
                json!({"issues":"read","metadata":"read","contents":"read"}),
            ),
            ("username", Value::Null),
        ] {
            let mut other = record.clone();
            other[field] = value;
            assert!(
                Registration::parse(other.to_string().as_bytes()).is_none(),
                "{field}"
            );
        }
    }

    fn public_enrollment() -> Value {
        json!({"isolated_https":true, "public_read_v1":true, "account_id":1,
            "username":"alice", "repo":"demo/client", "repo_id":99})
    }

    #[test]
    fn public_read_requires_explicit_isolation_and_excludes_all_other_grants() {
        let valid = |v: &Value| Registration::parse(v.to_string().as_bytes()).is_some();
        assert!(valid(&public_enrollment()));
        let mut app = enrollment();
        app["public_read_v1"] = json!(true);
        assert!(!valid(&app));
        for (field, value) in [
            ("isolated_https", json!(false)),
            ("public_read_v1", json!(false)),
            ("account_id", json!(0)),
            ("username", json!("")),
            ("repo_id", json!(0)),
            ("repo", json!("demo/client/other")),
            ("token", json!("")),
            ("claim_sandbox", Value::Null),
            ("binding", Value::Null),
            ("resource_group_v1", json!([])),
        ] {
            let mut record = public_enrollment();
            record[field] = value;
            assert!(!valid(&record), "{field}");
        }
    }

    fn issue(number: u64) -> Value {
        let repo = "demo/client";
        json!({
          "url":format!("https://api.github.com/repos/{repo}/issues/{number}"),
          "repository_url":format!("https://api.github.com/repos/{repo}"),
          "html_url":format!("https://github.com/{repo}/issues/{number}"),
          "title":"示例","state":"open","assignees":[],"comments":0,
          "number":number,"id":1000+number,
          "issue_dependencies_summary":{"total_blocked_by":0,"blocked_by":0},
          "labels":[{"name":"type:ticket"},{"name":"ready-for-agent"}],
          "body":"## 验收标准\n- [ ] AC01 保留输入\n## 父 spec\n#3\n## 依赖（Blocked by）\nNone"
        })
    }

    fn delivery() -> HashMap<String, Value> {
        predecessor(41, 58, 89, ["a", "b", "d"], 3)
    }

    fn predecessor(
        n: u64,
        pr: u64,
        id: u64,
        versions: [&str; 3],
        ahead: u64,
    ) -> HashMap<String, Value> {
        let api = "https://api.github.com/repos/demo/client";
        let html = "https://github.com/demo/client";
        let repo = json!({"full_name":"demo/client","id":99,"visibility":"public","private":false});
        let [base, merge, head] = versions.map(|prefix| prefix.repeat(40));
        let main = "c".repeat(40);
        let mut root = issue(42);
        root["body"] = json!(root["body"].as_str().unwrap().replace("None", "#41"));
        root["issue_dependencies_summary"]["total_blocked_by"] = json!(1);
        let mut parent = issue(3);
        parent["labels"] = json!([{"name":"type:spec"}]);
        parent["body"] = json!(
            "## 验收标准\n验收\n## 实现决策\n只读\n## 不在本次范围\n写入\n## 待确认问题\nNone"
        );
        let mut prior = issue(n);
        prior["state"] = json!("closed");
        prior["state_reason"] = json!("completed");
        prior["closed_at"] = json!("2026-01-01T12:00:02Z");
        let merged = "2026-01-01T12:00:01Z";
        let body = format!("## 关联 spec / ticket\n\n- Closes #{n}");
        let pull = json!({"id":id,"number":pr,"state":"closed","merged":true,"merged_at":merged,
            "merge_commit_sha":merge,"url":format!("{api}/pulls/{pr}"),"html_url":format!("{html}/pull/{pr}"),
            "issue_url":format!("{api}/issues/{pr}"),"title":"交付","body":body,
            "base":{"ref":"main","sha":base,"repo":repo},"head":{"ref":"feature","sha":head,"repo":repo}});
        let timeline = json!([{"event":"cross-referenced","source":{"type":"issue","issue":{
            "number":pr,"id":1000+pr,"url":pull["issue_url"],"html_url":pull["html_url"],"repository_url":api,
            "state":"closed","title":"交付","body":body,
            "pull_request":{"url":pull["url"],"merged_at":merged,"html_url":pull["html_url"]}}}},
            {"event":"closed","id":82+n,"created_at":"2026-01-01T12:00:03Z","commit_id":null,"commit_url":null}]);
        let comparison = format!("compare/{merge}...{main}");
        HashMap::from([
            ("".into(), repo),
            ("issues/42".into(), root),
            ("issues/42/comments?per_page=100".into(), json!([])),
            ("issues/3".into(), parent),
            (format!("issues/{n}"), prior.clone()),
            (
                "issues/42/dependencies/blocked_by?per_page=100".into(),
                json!([prior]),
            ),
            (format!("issues/{n}/timeline?per_page=100"), timeline),
            (format!("pulls/{pr}"), pull.clone()),
            (format!("commits/{merge}/pulls?per_page=100"), json!([pull])),
            (
                "git/ref/heads/main".into(),
                json!({"ref":"refs/heads/main","url":format!("{api}/git/refs/heads/main"),
                "object":{"type":"commit","sha":main,"url":format!("{api}/git/commits/{main}")}}),
            ),
            (
                format!("git/commits/{merge}"),
                json!({"sha":merge,"url":format!("{api}/git/commits/{merge}"),
                "html_url":format!("{html}/commit/{merge}"),"message":format!("交付\n\n{body}"),"parents":[{"sha":base}]}),
            ),
            (
                format!("{comparison}?per_page=1&page=2"),
                json!({"url":format!("{api}/{comparison}"),
                "html_url":format!("{html}/{comparison}"),"base_commit":{"sha":merge},"merge_base_commit":{"sha":merge},
                "status":"ahead","total_commits":ahead,"ahead_by":ahead,"behind_by":0}),
            ),
        ])
    }

    #[tokio::test]
    async fn public_read_rejects_conflicting_pull_and_commit_identities_across_predecessors() {
        let registration = Registration::parse(public_enrollment().to_string().as_bytes()).unwrap();
        let mut data = delivery();
        let root = data.get_mut("issues/42").unwrap();
        root["body"] = json!(root["body"].as_str().unwrap().replace("#41", "#41、#40"));
        root["issue_dependencies_summary"]["total_blocked_by"] = json!(2);
        for (case, id, commits, ahead) in [
            ("consecutive", 90, ["b", "f", "e"], 2),
            ("pull_id", 89, ["b", "f", "e"], 2),
            ("merge", 90, ["a", "b", "e"], 3),
            ("head", 90, ["b", "f", "d"], 2),
            ("cycle", 90, ["b", "a", "e"], 2),
            ("distance", 90, ["b", "f", "e"], 1),
        ] {
            let next = predecessor(40, 59, id, commits, ahead);
            let second = std::cell::Cell::new(false);
            let preview = registration
                .preview(42, |path| {
                    let key = path
                        .strip_prefix("repos/demo/client")
                        .unwrap()
                        .trim_start_matches('/');
                    if key == "issues/40" {
                        second.set(true);
                    }
                    let response = match key {
                        "issues/42/dependencies/blocked_by?per_page=100" => {
                            json!([data["issues/41"], next["issues/40"]])
                        }
                        "issues/42" => data[key].clone(),
                        _ if second.get() => next[key].clone(),
                        _ => data[key].clone(),
                    };
                    std::future::ready(Some(response))
                })
                .await
                .unwrap();
            let valid = case == "consecutive";
            assert_eq!(preview.ticket["candidate"], valid, "{case}");
            assert_eq!(
                preview.ticket["reasons"],
                if valid {
                    json!([])
                } else {
                    json!(["merge_unverified"])
                },
                "{case}"
            );
            let items = preview.ticket["dependencies"].as_array().unwrap();
            assert_eq!(items.len(), 2);
            assert!(
                items
                    .iter()
                    .all(|item| item.get("delivery").is_some() == valid),
                "{case}"
            );
        }
    }

    #[tokio::test]
    async fn public_read_verifies_delivery_before_unblocking_each_predecessor() {
        let registration = Registration::parse(public_enrollment().to_string().as_bytes()).unwrap();
        let mut data = delivery();
        let get = |path: String| {
            let key = path
                .strip_prefix("repos/demo/client")
                .unwrap()
                .trim_start_matches('/');
            std::future::ready(Some(data[key].clone()))
        };
        let preview = registration.preview(42, get).await.unwrap();
        assert_eq!(preview.ticket["candidate"], true);
        assert_eq!(preview.ticket["reasons"], json!([]));
        assert_eq!(
            preview.ticket["dependencies"],
            json!([{"number":41,"issue_id":"1041","state":"closed",
            "delivery":{"pull":58,"merge":"b".repeat(40),"main":"c".repeat(40)}}])
        );

        let app = Registration::parse(enrollment().to_string().as_bytes()).unwrap();
        let original = app
            .preview(42, |path| match path.as_str() {
                "installation/repositories?per_page=1" => {
                    std::future::ready(Some(json!({"total_count":1, "repositories":[data[""]]})))
                }
                "repos/demo/client/issues/42"
                | "repos/demo/client/issues/3"
                | "repos/demo/client/issues/42/comments?per_page=100"
                | "repos/demo/client/issues/42/dependencies/blocked_by?per_page=100" => get(path),
                _ => panic!("unexpected installation request {path}"),
            })
            .await
            .unwrap();
        assert_eq!(original.ticket["candidate"], false);
        assert_eq!(original.ticket["reasons"], json!(["merge_unverified"]));
        assert_eq!(
            original.ticket["dependencies"],
            json!([{"number":41,"state":"closed"}])
        );

        let item = data.get_mut("issues/42").unwrap();
        item["body"] = json!(item["body"].as_str().unwrap().replace("#41", "#41、#40"));
        item["issue_dependencies_summary"] = json!({"total_blocked_by":2,"blocked_by":1});
        data.get_mut("issues/42/dependencies/blocked_by?per_page=100")
            .unwrap()
            .as_array_mut()
            .unwrap()
            .push(issue(40));
        let mixed = registration
            .preview(42, |path| {
                let key = path
                    .strip_prefix("repos/demo/client")
                    .unwrap()
                    .trim_start_matches('/');
                std::future::ready(Some(data[key].clone()))
            })
            .await
            .unwrap();
        assert_eq!(mixed.ticket["candidate"], false);
        assert_eq!(mixed.ticket["reasons"], json!(["open_dependency"]));
        assert_eq!(
            mixed.ticket["dependencies"][0],
            preview.ticket["dependencies"][0]
        );
        assert_eq!(
            mixed.ticket["dependencies"][1],
            json!({"number":40,"state":"open","issue_id":"1040"})
        );
    }

    #[tokio::test]
    async fn public_read_preserves_unrelated_blocks_and_rejects_partial_or_changing_delivery() {
        let registration = Registration::parse(public_enrollment().to_string().as_bytes()).unwrap();
        let mut data = delivery();
        let timeline = "issues/41/timeline?per_page=100";
        let deps = "issues/42/dependencies/blocked_by?per_page=100";
        let mut root = data["issues/42"].clone();
        root["state"] = json!("closed");
        root["assignees"] = json!([{"login":"alice"}]);
        data.insert("issues/42".into(), root);
        for scenario in [
            "ok",
            "open",
            "fallback",
            "fallback_collision",
            "other_number",
            "direct_id",
            "wrong_id",
            "duplicate_id",
            "parent_id",
            "duplicate_ref",
            "missing_ref",
            "old_close",
            "wrong_close",
            "branch",
            "repo",
            "unmerged",
            "wrong_pull",
            "bad_parent",
            "base_is_main",
            "head_is_base",
            "head_is_main",
            "bad_commit",
            "prose",
            "wrong_issue",
            "links",
            "comparison",
            "unreachable",
            "main",
            "parent",
            "prior",
            "timeline",
        ] {
            let calls = std::cell::RefCell::new(HashSet::new());
            let preview = registration
                .preview(42, |path| {
                    let key = path
                        .strip_prefix("repos/demo/client")
                        .unwrap()
                        .trim_start_matches('/');
                    let again = !calls.borrow_mut().insert(key.to_owned());
                    let mut value = data[key].clone();
                    match (scenario, key) {
                        ("open", "issues/42") => {
                            value["issue_dependencies_summary"]["blocked_by"] = json!(1)
                        }
                        ("open", p) if p == deps => value[0]["state"] = json!("open"),
                        ("fallback" | "fallback_collision", "issues/42") => {
                            value["issue_dependencies_summary"]["total_blocked_by"] = json!(0)
                        }
                        ("fallback" | "fallback_collision", p) if p == deps => value = json!([]),
                        ("fallback_collision", "issues/41") => value["id"] = json!(1042),
                        ("other_number", "issues/42") => {
                            value["body"] =
                                json!(value["body"].as_str().unwrap().replace("#41", "#3"))
                        }
                        ("other_number", p) if p == deps => {
                            let mut duplicate = issue(3);
                            duplicate["state"] = json!("closed");
                            duplicate["id"] = json!(1041);
                            value[0] = duplicate;
                        }
                        ("direct_id", "issues/41") => value["id"] = json!(777),
                        ("parent_id", "issues/3") if again => value["id"] = json!(888),
                        ("prior", p) if p == deps && again => value[0]["id"] = json!(888),
                        ("wrong_id", p) if p == timeline => {
                            value[0]["source"]["issue"]["id"] = json!(1041)
                        }
                        ("duplicate_id", p) if p == timeline => {
                            value[0]["source"]["issue"]["id"] = json!(1042)
                        }
                        ("duplicate_ref", p) if p == timeline => {
                            value = json!([value[0], value[0], value[1]])
                        }
                        ("missing_ref", p) if p == timeline => value = json!([value[1]]),
                        ("old_close", p) if p == timeline => {
                            value[1]["created_at"] = json!("2026-02-01T12:00:00Z")
                        }
                        ("wrong_close", p) if p == timeline => {
                            value[1]["commit_id"] = json!("e".repeat(40))
                        }
                        ("timeline", p) if p == timeline && again => value[1]["id"] = json!(456),
                        ("branch", "pulls/58") => value["base"]["ref"] = json!("release"),
                        ("repo", "pulls/58") => value["head"]["repo"]["id"] = json!(88),
                        ("unmerged", "pulls/58") => value["merged"] = json!(false),
                        ("wrong_pull", "pulls/58") => value["number"] = json!(59),
                        ("base_is_main" | "head_is_base" | "head_is_main", path) => {
                            let mut pull = data["pulls/58"].clone();
                            let main = &data["git/ref/heads/main"]["object"]["sha"];
                            match scenario {
                                "base_is_main" => pull["base"]["sha"] = main.clone(),
                                "head_is_base" => pull["head"]["sha"] = pull["base"]["sha"].clone(),
                                _ => pull["head"]["sha"] = main.clone(),
                            }
                            if path == "pulls/58" {
                                value = pull;
                            } else if path.starts_with("git/commits/") {
                                value["parents"][0]["sha"] = pull["base"]["sha"].clone();
                            } else if path.starts_with("commits/") {
                                value[0] = pull;
                            }
                        }
                        ("bad_parent", p) if p.starts_with("git/commits/") => {
                            value["parents"][0]["sha"] = json!("f".repeat(40))
                        }
                        ("bad_commit", p) if p.starts_with("git/commits/") => {
                            value["sha"] = json!("f".repeat(40))
                        }
                        ("prose" | "wrong_issue", p) => {
                            let body = if scenario == "prose" {
                                "## 关联 spec / ticket\n\nCloses #41"
                            } else {
                                "## 关联 spec / ticket\n\n- Closes #410"
                            };
                            if p == timeline {
                                value[0]["source"]["issue"]["body"] = json!(body);
                            }
                            if p == "pulls/58" {
                                value["body"] = json!(body);
                            }
                            if p.starts_with("commits/") {
                                value[0]["body"] = json!(body);
                            }
                            if p.starts_with("git/commits/") {
                                value["message"] = json!(format!("交付\n\n{body}"));
                            }
                        }
                        ("links", p) if p.starts_with("commits/") => {
                            value = json!([value[0], value[0]])
                        }
                        ("comparison", p) if p.starts_with("compare/") => {
                            value["url"] =
                                json!("https://api.github.com/repos/demo/other/compare/other")
                        }
                        ("unreachable", p) if p.starts_with("compare/") => {
                            value["merge_base_commit"]["sha"] = json!("f".repeat(40))
                        }
                        ("main", "git/ref/heads/main") if again => {
                            value["object"]["sha"] = json!("e".repeat(40))
                        }
                        ("parent", "issues/3") if again => value["title"] = json!("新标题"),
                        _ => {}
                    }
                    std::future::ready(Some(value))
                })
                .await;
            if matches!(
                scenario,
                "fallback_collision" | "other_number" | "parent" | "parent_id" | "prior"
            ) {
                assert!(preview.is_none(), "{scenario}");
                continue;
            }
            let ticket = preview.unwrap().ticket;
            assert_eq!(ticket["candidate"], false, "{scenario}");
            assert_eq!(
                ticket["dependencies"][0].get("delivery").is_some(),
                scenario == "ok",
                "{scenario}"
            );
            let mut expected = vec!["closed", "assigned"];
            if scenario != "ok" {
                expected.push(if scenario == "open" {
                    "open_dependency"
                } else {
                    "merge_unverified"
                });
            }
            assert_eq!(ticket["reasons"], json!(expected), "{scenario}");
        }
    }

    #[tokio::test]
    async fn public_read_rechecks_repository_and_keeps_closed_dependencies_unverified() {
        let record = public_enrollment();
        let registration = Registration::parse(record.to_string().as_bytes()).unwrap();
        let repo = json!({"full_name":"demo/client","id":99,"visibility":"public","private":false});
        for (scenario, field, value) in [
            ("ok", "id", json!(99)),
            ("repo", "id", json!(88)),
            ("repo", "full_name", json!("demo/Client")),
            ("repo", "private", json!(true)),
            ("repo", "visibility", Value::Null),
            ("repo", "visibility", json!("private")),
            ("changed", "id", json!(12345)),
            ("changed", "state", json!("closed")),
            (
                "parent",
                "repository_url",
                json!("https://api.github.com/repos/demo/Client"),
            ),
            ("dependency", "id", Value::Null),
            ("dependency", "id", json!(1042)),
            ("dependency", "id", json!(1003)),
        ] {
            let checks = &std::cell::Cell::new(0);
            let reads = &std::cell::Cell::new(0);
            let (repo, value) = (&repo, &value);
            let result = registration.preview(42, |path| async move {
                Some(match path.as_str() {
                    "repos/demo/client" => {
                        let mut current = repo.clone();
                        if checks.replace(checks.get() + 1) > 0 && scenario == "repo" {
                            current[field] = value.clone();
                        }
                        current
                    }
                    "repos/demo/client/issues/42" => {
                        let mut root = issue(42);
                        root["body"] = json!(root["body"].as_str()?.replace("None", "#41"));
                        root["issue_dependencies_summary"]["total_blocked_by"] = json!(1);
                        if reads.replace(reads.get() + 1) > 0 && scenario == "changed" {
                            root[field] = value.clone();
                        }
                        root
                    }
                    "repos/demo/client/issues/42/comments?per_page=100" => json!([]),
                    "repos/demo/client/issues/3" => {
                        let mut parent = issue(3);
                        parent["labels"] = json!([{"name":"type:spec"}]);
                        parent["body"] = json!("## 验收标准\n验收\n## 实现决策\n只读\n## 不在本次范围\n写入\n## 待确认问题\nNone");
                        if scenario == "parent" {
                            parent[field] = value.clone();
                        }
                        parent
                    }
                    "repos/demo/client/git/ref/heads/main" => return None,
                    "repos/demo/client/issues/42/dependencies/blocked_by?per_page=100" => {
                        let mut prior = issue(41);
                        prior["state"] = json!("closed");
                        if scenario == "dependency" {
                            prior[field] = value.clone();
                        }
                        json!([prior])
                    }
                    _ => panic!("unexpected GET {path}"),
                })
            }).await;
            if scenario == "ok" {
                assert_eq!(checks.get(), 2);
                let ticket = result.unwrap().ticket;
                assert_eq!(ticket["candidate"], false);
                assert_eq!(ticket["reasons"], json!(["merge_unverified"]));
                assert_eq!(ticket["dependencies"][0]["number"], 41);
                assert_eq!(ticket["parent"]["number"], 3);
            } else {
                assert!(result.is_none(), "{scenario} {field}");
            }
        }
    }

    #[tokio::test]
    async fn preview_checks_the_installation_and_complete_context_before_returning_data() {
        let record = enrollment();
        let registration = Registration::parse(record.to_string().as_bytes()).unwrap();
        let mut parent = issue(3);
        parent["labels"] = json!([{"name":"type:spec"}]);
        parent["body"] = json!(
            "## 验收标准\n- [ ] AC01 保留输入\n## 实现决策\n只读\n## 不在本次范围\n写入\n## 待确认问题\nNone\n## 执行信息\nprivate"
        );
        let installation =
            json!({"total_count":1,"repositories":[{"id":99,"full_name":"demo/client"}]});
        let cases = [
            ("ok", true),
            ("new_requirement", true),
            ("98_comments", true),
            ("99_comments", true),
            ("100_comments", false),
            ("wrong_repo", false),
            ("second_repo", false),
            ("changed", false),
            ("missing_parent", false),
            ("missing_comments", false),
            ("credential", false),
            ("wrong_ticket", false),
        ];
        let mut original = None;
        for (scenario, valid) in cases {
            let mut root = issue(42);
            if scenario == "new_requirement" {
                root["body"] = json!(format!(
                    "## 实现指引\n3. 必测重启\n{}",
                    root["body"].as_str().unwrap()
                ));
            }
            if scenario == "credential" {
                root["title"] = record["token"].clone();
            }
            if scenario == "wrong_ticket" {
                root["number"] = json!(45);
            }
            let count = match scenario {
                "98_comments" => 98,
                "99_comments" => 99,
                "100_comments" => 100,
                _ => 0,
            };
            root["comments"] = json!(count);
            let checks = &std::cell::Cell::new(0);
            let (installation, root, parent) = (&installation, &root, &parent);
            let result = registration
                .preview(42, |path: String| async move {
                    Some(match path.as_str() {
                        "installation/repositories?per_page=1" => {
                            checks.set(checks.get() + 1);
                            let mut value = installation.clone();
                            if scenario == "wrong_repo" || scenario == "changed" && checks.get() > 1
                            {
                                value["repositories"][0]["id"] = json!(777);
                            }
                            if scenario == "second_repo" {
                                value["total_count"] = json!(2);
                            }
                            value
                        }
                        "repos/demo/client/issues/42" => root.clone(),
                        "repos/demo/client/issues/3" if scenario != "missing_parent" => {
                            parent.clone()
                        }
                        "repos/demo/client/issues/42/comments?per_page=100"
                            if scenario != "missing_comments" =>
                        {
                            Value::Array(
                                (1..=count)
                                    .map(|id| {
                                        json!({
                                            "id":id,"issue_url":root["url"],"body":"ordinary"
                                        })
                                    })
                                    .collect(),
                            )
                        }
                        "repos/demo/client/issues/42/dependencies/blocked_by?per_page=100" => {
                            json!([])
                        }
                        _ => return None,
                    })
                })
                .await;
            assert_eq!(result.is_some(), valid, "{scenario}");
            if let Some(preview) = result {
                assert_eq!(preview.can_comment, count <= 98, "{scenario}");
                if scenario == "ok" {
                    original = Some((preview.ticket.clone(), preview.proof_digest()));
                } else if scenario == "new_requirement" {
                    let (ticket, digest) = original.as_ref().unwrap();
                    assert_eq!(&preview.ticket, ticket);
                    assert_ne!(&preview.proof_digest(), digest);
                }
                let ticket = preview.ticket;
                assert_eq!(ticket["candidate"], true);
                assert_eq!(ticket["issue_id"], "1042");
                assert!(
                    ticket["parent"]["constraints"]
                        .as_str()
                        .unwrap()
                        .contains("只读")
                );
                assert!(!ticket.to_string().contains("private"));
                assert!(
                    !ticket
                        .to_string()
                        .contains(record["token"].as_str().unwrap())
                );
                assert_eq!(checks.get(), 2);
            }
        }
    }
}

#[test]
fn batch_requires_an_explicit_sandbox_plan_matching_the_worktree_allowlist() {
    let mut record = json!({
        "isolated_https":true, "account_id":1, "username":"alice","repo":"a/b","repo_id":7,"installation_id":1,
        "identity_sha256":"","permissions":{"issues":"read","metadata":"read"},"token":"",
        "claim_sandbox":{"actor":"tester","actor_id":5,"socket":"/mock","number":5,"issue_id":51},
        "binding":{"environment_id":"linux","instance_id":"test","uid":7,"isolated_linux":true,"repo":"a/b",
            "repo_id":7,"session_id":"new","username":"alice","system_account":"user","project":"/p",
            "directory":"/p/site","branch":"demo","common_dir":"/p/site/.git","directories":[[1,1],[1,2],[1,3],[1,3]],"config_sha256":"a".repeat(64)},
        "task_worktree_v1":{"base":"a".repeat(40),"tickets":[[5,51],[6,52]]}
    });
    let valid = |v: &Value| Registration::parse(v.to_string().as_bytes()).is_some();
    assert_eq!(valid(&record), cfg!(target_os = "linux"));
    record["batch_v1"] = json!([{"number":5,"dependencies":[],"files":["src/a"]},{"number":6,"dependencies":[5],"files":["src/b"]}]);
    assert_eq!(valid(&record), cfg!(target_os = "linux"));
    for (key, value) in [
        ("number", json!(7)),
        ("files", json!(["src/../b"])),
        ("dependencies", json!([7])),
    ] {
        let mut bad = record.clone();
        bad["batch_v1"][1][key] = value;
        assert!(!valid(&bad));
    }
    record["task_worktree_v1"] = Value::Null;
    assert!(!valid(&record));
}
