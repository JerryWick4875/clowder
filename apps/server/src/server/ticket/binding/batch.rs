//! The browser authorizes a fixed set of effects. A Server worker owns the
//! loop after confirmation. Only the database awards dispatch rights.
use super::*;
use crate::db::StoreError;
use crate::db::development::{
    ClaimEffect::*,
    Creation, Step,
    batch::{
        Entry,
        Status::{self, *},
    },
};
use clowder_protocol::WorktreeAction;
use tokio::time::timeout;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    numbers: Vec<i64>,
    slots: usize,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Switch {
    id: String,
    revision: u32,
}

pub(in crate::server::ticket) enum SchedulerExit {
    Idle,
    Failed,
}

pub(in crate::server::ticket) struct Pending {
    queue: Vec<(Target, Creation)>,
    approvals: Value,
    expires: Instant,
}

fn active_reason(step: Step, phase: Phase, created: bool, stopped: bool) -> &'static str {
    match (step, phase) {
        (Step::Claim(Comment), Phase::Confirmed) => "已领取，下一步请本人确认",
        _ if stopped || phase == Phase::Unknown => "结果待核对，保留名额",
        _ if created => "工作树已创建，正在核对领取",
        _ => "正在创建工作树",
    }
}

fn verified_reason(task: &DevelopmentTask) -> Option<&'static str> {
    Some(match (&task.entry()?.status, task.step) {
        (Review, _) => "已领取，等待评审。请本人在评审后查询批次",
        (Rework, _) => "返修中，保留原绑定。请本人在原分支核对返修",
        (_, Step::Implement) => "工作树已核实，尚未领取。请本人核对原票，勿重复建树",
        (_, Step::Claim(Assign)) => "已核实领取 1/4，后续待核对。请本人检查原票的标签和评论",
        (_, Step::Claim(AddProgress)) => {
            "已核实领取 2/4，后续待核对。请本人检查原票的待领标签和评论"
        }
        (_, Step::Claim(RemoveReady)) => "已核实领取 3/4，后续待核对。请本人检查原票的领取评论",
        (_, Step::Claim(Comment)) => "已核实领取，交付待核对。请查询原批次，勿重复操作",
        _ => return None,
    })
}

#[test]
fn stopped_batch_preserves_confirmed_claims_and_marks_unsettled_work_for_verification() {
    use Phase::{Confirmed, Sent};
    assert_eq!(
        active_reason(Step::Claim(Comment), Confirmed, true, true),
        "已领取，下一步请本人确认"
    );
    assert_eq!(
        active_reason(Step::Claim(Assign), Sent, true, false),
        "工作树已创建，正在核对领取"
    );
    for (step, phase, created) in [
        (Step::Claim(Assign), Sent, true),
        (Step::Claim(Assign), Confirmed, true),
        (Step::Implement, Sent, false),
    ] {
        assert_eq!(
            active_reason(step, phase, created, true),
            "结果待核对，保留名额"
        );
    }
}

impl Trial {
    pub(super) async fn batch_request(
        self: &Arc<Self>,
        state: &AppState,
        login: i64,
        input: &Input,
    ) -> Option<Response> {
        let _slot = self.permits.try_acquire().ok()?;
        if input.number != 0
            || input.patch.is_some()
            || input.development_v1.is_some()
            || input.report.is_some()
            || input.ticket_digest.is_some()
            || !clowder_protocol::is_valid_chat_request_id(&input.request_id)
            || clowder_github::contains_secret(&input.request_id)
        {
            return None;
        }
        let owner = self.registration.account_id;
        let p = self.registration.binding.as_ref()?;
        let body = match input.action {
            Action::InspectBatch if input.confirmation.is_none() => {
                let choice: Choice = serde_json::from_value(input.approvals.clone()?).ok()?;
                let _lock = self.inspection.lock().await;
                timeout(
                    Duration::from_secs(60),
                    self.inspect_batch(state, login, input, p, choice),
                )
                .await
                .ok()??
            }
            Action::StartBatch => {
                let key = input.confirmation.as_ref()?;
                let mut pending = self.batches.lock().ok()?;
                if let Some(plan) = pending.remove(key) {
                    let (target, creation) = plan.queue.first()?;
                    if creation.login != login
                        || creation.batch.as_ref()?.id != input.request_id
                        || input.approvals.as_ref() != Some(&plan.approvals)
                    {
                        return None;
                    }
                    let generation = target.binding.generation;
                    state.targets.with_generation_current(
                        &p.environment_id,
                        generation,
                        || {
                            if Instant::now() >= plan.expires {
                                return None;
                            }
                            state
                                .store
                                .development_tasks()
                                .start_batch(owner, &plan.queue)
                                .ok()
                        },
                    )??;
                    let trial = self.clone();
                    let state = state.clone();
                    tokio::spawn(async move {
                        let result = trial.schedule(state, login, generation).await;
                        // A lost claim receipt can leave no work to poll. Queries
                        // take over delivery checks on either exit, but only an
                        // error disables the original queue controls.
                        if let Err(error) = result {
                            let _ = trial.batch_exit.set(SchedulerExit::Failed);
                            match error {
                                StoreError::RequestConflict => {
                                    tracing::warn!("batch authorization or task changed")
                                }
                                _ => tracing::error!(
                                    "batch scheduler storage error; verify original operations"
                                ),
                            }
                        } else {
                            let _ = trial.batch_exit.set(SchedulerExit::Idle);
                        }
                    });
                } else {
                    let prior = state
                        .store
                        .development_tasks()
                        .by_request(owner, &input.request_id)
                        .ok()??;
                    let c = prior.creation.as_ref()?;
                    if c.login != login
                        || prior.entry()?.id != input.request_id
                        || prior.target.binding.authority_revision != self.authority
                        || c.confirmation_hash != digest(&json!([key, input.approvals.as_ref()?]))
                    {
                        return None;
                    }
                }
                self.batch_view(state, login, p, &[])?
            }
            Action::PauseBatch | Action::ResumeBatch if input.confirmation.is_none() => {
                let switch: Switch = serde_json::from_value(input.approvals.clone()?).ok()?;
                let tasks = state.store.development_tasks();
                let rows = tasks.batch(owner, p.repo_id).ok()?;
                let task = rows.iter().find(|t| t.queued().is_some())?;
                let e = task.queued()?;
                let b = &task.target.binding;
                if switch.id != e.id
                    || switch.revision != e.control.revision
                    || task.creation.as_ref()?.registration != self.batch_registration()?
                    || b.authority_revision != self.authority
                    || matches!(self.batch_exit.get(), Some(SchedulerExit::Failed))
                {
                    return None;
                }
                state
                    .targets
                    .with_generation_current(&p.environment_id, b.generation, || {
                        tasks.set_batch_paused(
                            owner,
                            login,
                            task,
                            input.action == Action::PauseBatch,
                        )
                    })?
                    .ok()?;
                self.batch_view(state, login, p, &[])?
            }
            Action::BatchStatus if input.approvals.is_none() && input.confirmation.is_none() => {
                self.batch_status(state, login, p).await?
            }
            _ => return None,
        };
        state.store.is_login_session_valid(login,auth::now_unix_secs()).ok()?.then(||
            Json(json!({"repo":input.repo,"revision":input.revision,"request_id":input.request_id,"batch":body})).into_response())
    }

    fn batch_registration(&self) -> Option<String> {
        Some(digest(&json!([
            self.creation_registration()?,
            self.registration.batch_v1.as_ref()?,
            self.registration.claim_sandbox.as_ref()?.socket
        ])))
    }

    async fn inspect_batch(
        &self,
        state: &AppState,
        login: i64,
        input: &Input,
        p: &WorktreePermit,
        choice: Choice,
    ) -> Option<Value> {
        let mock = self.registration.claim_sandbox.as_ref()?;
        let permits = self.registration.batch_v1.as_ref()?;
        let generation = state.presence.current_generation(&p.environment_id)?;
        let tasks = state.store.development_tasks();
        let owner = self.registration.account_id;
        if choice.numbers.len() > 16
            || !(1..=choice.numbers.len()).contains(&choice.slots)
            || !choice.numbers.windows(2).all(|w| w[0] < w[1])
            || !tasks.batch(owner, p.repo_id).ok()?.is_empty()
            || tasks.for_worktree(owner, p.directories[1]).ok()?.is_some()
        {
            return None;
        }
        let key = auth::generate_token();
        let mut queue = vec![];
        let mut items = vec![];
        let mut actions = vec![];
        for number in choice.numbers {
            let item = permits.iter().find(|i| i.number == number)?;
            let preview = self
                .registration
                .preview(number as u64, |path| self.get(path))
                .await?;
            let ticket = &preview.ticket;
            if ticket["candidate"] != true
                || !preview.can_comment
                || tasks.for_ticket(owner, p.repo_id, number).ok()?.is_some()
            {
                return None;
            }
            let target = self
                .inspect_target(state, p, generation, number, ticket, None)
                .await?;
            let b = &target.binding;
            let request_id = auth::generate_token();
            let claim = Claim {
                bound_request: if queue.is_empty() {
                    input.request_id.clone()
                } else {
                    auth::generate_token()
                },
                repo: p.repo.clone(),
                actor: mock.actor.clone(),
                actor_id: mock.actor_id,
                digest: digest(ticket),
                comment: format!(
                    "agent: Clowder/{request_id} | branch: {} | started: {}",
                    b.branch,
                    auth::now_unix_secs()
                ),
                request_id,
            };
            let approval = json!({"number":number,"create":b.branch,"assign":claim.actor,
                "add":"in-progress","remove":"ready-for-agent","comment":claim.comment});
            actions.push(approval.clone());
            items.push(json!({"number":number,"title":ticket["title"],"issue_id":ticket["issue_id"],
                "acceptance":ticket["acceptance"],"constraints":ticket["parent"]["constraints"],
                "files":item.files,"dependencies":item.dependencies,"session":b.session_id,"directory":b.directory,"actions":approval}));
            let entry = Entry {
                control: Default::default(),
                id: input.request_id.clone(),
                slots: choice.slots,
                files: item.files.clone(),
                dependencies: item.dependencies.clone(),
                claim,
                status: Queued,
            };
            queue.push((
                target,
                Creation {
                    login,
                    registration: self.batch_registration()?,
                    digest: preview.proof_digest(),
                    confirmation_hash: String::new(),
                    result: None,
                    batch: Some(entry),
                },
            ));
        }
        let approvals = json!({"slots":choice.slots,"actions":actions});
        let hash = digest(&json!([key, approvals]));
        for (_, creation) in &mut queue {
            creation.confirmation_hash.clone_from(&hash)
        }
        let mut pending = self.batches.lock().ok()?;
        pending.retain(|_, p| p.expires > Instant::now());
        if pending.len() >= 8
            || pending.values().any(|p| {
                p.queue[0]
                    .1
                    .batch
                    .as_ref()
                    .is_some_and(|e| e.id == input.request_id)
            })
        {
            return None;
        }
        let preview = json!({"confirmation":key,"items":items,"slots":choice.slots,
            "actor_id":mock.actor_id.to_string(),"environment":p.environment_id,"account":p.system_account,
            "instance":p.instance_id,"source":p.directory,"base":queue.first()?.0.binding.base});
        pending.insert(
            key,
            Pending {
                queue,
                approvals,
                expires: Instant::now() + Duration::from_secs(120),
            },
        );
        Some(preview)
    }

    async fn batch_status(
        &self,
        state: &AppState,
        login: i64,
        p: &WorktreePermit,
    ) -> Option<Value> {
        let tasks = state.store.development_tasks();
        let rows = tasks.batch(self.registration.account_id, p.repo_id).ok()?;
        let registration = self.batch_registration()?;
        let mut verified = Vec::new();
        let Some(generation) = state.presence.current_generation(&p.environment_id) else {
            return self.batch_view(state, login, p, &verified);
        };
        // Share the browser's deadline across the occupied slots. Never race
        // an active dispatcher for an operation it may still be issuing.
        let occupied = rows
            .iter()
            .filter(|t| t.entry().is_some_and(|e| e.status.occupies()));
        let limit = Duration::from_secs(60) / occupied.clone().count().max(1) as u32;
        for task in occupied {
            let approval = task.creation.as_ref()?;
            let b = &task.target.binding;
            let detached = b.authority_revision != self.authority
                || b.generation != generation
                || self.batch_exit.get().is_some();
            let incomplete = task.entry()?.status == Unverified
                && (task.step != Step::Claim(Comment) || task.phase != Phase::Confirmed);
            if approval.login == login
                && approval.registration == registration
                && (detached || incomplete)
                && let Ok(Some(checked)) = timeout(
                    limit,
                    self.reconcile_batch_task(state, login, generation, task),
                )
                .await
            {
                verified.push(checked);
            }
        }
        if !state
            .targets
            .is_generation_current(&p.environment_id, generation)
        {
            verified.clear();
        }
        self.batch_view(state, login, p, &verified)
    }

    fn batch_origin(&self, state: &AppState, task: &DevelopmentTask) -> Option<DevelopmentTask> {
        let plan = &task.entry()?.claim;
        let origin = state
            .store
            .development_tasks()
            .by_request(self.registration.account_id, &plan.bound_request)
            .ok()??;
        if task.step == Step::Implement {
            return (origin == *task).then_some(origin);
        }

        // Claims copy the original creation. Only delivery progress in that
        // copy is mutable. A different attempt or approval cannot use it.
        let mut expected = task.creation.clone()?;
        expected.batch.as_mut()?.status = Active;
        (origin.task_id == task.task_id
            && origin.attempt_id == task.attempt_id
            && origin.target == task.target
            && origin.phase == Phase::Waiting
            && origin.creation.as_ref() == Some(&expected)
            && task.claim.as_ref()? == plan)
            .then_some(origin)
    }

    async fn reconcile_batch_task(
        &self,
        state: &AppState,
        login: i64,
        generation: u64,
        task: &DevelopmentTask,
    ) -> Option<DevelopmentTask> {
        let owner = self.registration.account_id;
        let tasks = state.store.development_tasks();
        let b = &task.target.binding;
        let origin = self.batch_origin(state, task)?;
        if task.step == Step::Implement {
            let preview = self
                .registration
                .preview(task.target.ticket.number as u64, |path| self.get(path))
                .await?;
            if preview.ticket["candidate"] != true
                || preview.proof_digest() != task.creation.as_ref()?.digest
                || !self.main_matches(b).await?
            {
                return None;
            }
            let (checked, verified, _) = self
                .worktree_result(state, login, origin, WorktreeAction::Lookup)
                .await?;
            return verified.then_some(checked);
        }

        self.registration
            .check_identity(&|path| self.get(path))
            .await?;
        let delivery = if task.step == Step::Claim(Comment) {
            self.delivery_receipt(task).await
        } else {
            None
        };
        let claim = self.checked_claim(task).await?;
        let status = delivery
            .filter(|(_, original)| *original == claim)
            .map_or(Unverified, |(status, _)| status);
        if !matches!(status, Merged { .. }) && !self.main_matches(b).await? {
            return None;
        }
        // A completion lookup can take several round trips. Check the
        // original worktree after those reads, before releasing its slot.
        let (_, verified, _) = self
            .worktree_result(state, login, origin, WorktreeAction::Lookup)
            .await?;
        if !verified {
            return None;
        }
        state
            .targets
            .with_generation_current(&b.environment_id, generation, || {
                tasks.reconcile_batch_claim(
                    owner,
                    login,
                    task,
                    claim["comment_id"].as_u64(),
                    status,
                )
            })?
            .ok()
    }

    fn batch_view(
        &self,
        state: &AppState,
        login: i64,
        p: &WorktreePermit,
        verified: &[DevelopmentTask],
    ) -> Option<Value> {
        let rows = state
            .store
            .development_tasks()
            .batch(self.registration.account_id, p.repo_id)
            .ok()?;
        let Some(first) = rows.first() else {
            return Some(Value::Null);
        };
        let registration = self.batch_registration()?;
        let mut used = 0;
        let mut control = None;
        let exit = self.batch_exit.get();
        let stopped = matches!(exit, Some(SchedulerExit::Failed));
        let mut enabled = !stopped;
        let mut items = vec![];
        for task in &rows {
            let e = task.entry()?;
            if task.creation.as_ref()?.registration != registration {
                return None;
            }
            let b = &task.target.binding;
            let stale = b.authority_revision != self.authority
                || !state
                    .targets
                    .is_generation_current(&b.environment_id, b.generation)
                || !state
                    .store
                    .is_login_session_valid(task.creation.as_ref()?.login, auth::now_unix_secs())
                    .ok()?;
            if e.status == Queued {
                control = Some(e.control);
                enabled &= !stale && task.creation.as_ref()?.login == login;
            }
            if e.status.occupies() {
                used += 1
            }
            let (stage, reason): (_, String) = match &e.status {
                Merged { commit, .. } => ("done", format!("已验收并合入主干 · {}", commit)),
                BaseChanged => (
                    "action",
                    "主干已变化，未派发。请重新核对并批准新基线".into(),
                ),
                Released => ("done", "已正式释放，尚未核实合入".into()),
                Blocked => (
                    "action",
                    "候选、前置或工作树已变化，未派发，请本人核对".into(),
                ),
                Queued if stale => ("action", "授权失效，未派发".into()),
                Queued if stopped => ("unknown", "调度已停止，未派发，待核对".into()),
                Queued if e.control.paused => ("queued", "已暂停领取，未派发".into()),
                _ if verified.contains(task) => {
                    let stage = match e.status {
                        Review => "review",
                        Rework => "rework",
                        _ if task.step == Step::Implement => "action",
                        _ => "unknown",
                    };
                    (stage, verified_reason(task)?.into())
                }
                _ if stale => ("unknown", "授权失效，待核对".into()),
                Review | Rework if stopped => {
                    ("unknown", "调度已停止，交付待核对，保留名额".into())
                }
                Review | Rework if exit.is_some() => ("unknown", "交付待核对，保留名额".into()),
                Queued => match task.wait_reason(&rows) {
                    Some(reason) => ("queued", reason),
                    None if matches!(exit, Some(SchedulerExit::Idle)) => {
                        ("action", "本轮调度已结束，未派发，请本人核对".into())
                    }
                    None => ("queued", "等待派发".into()),
                },
                Unverified => ("unknown", "结果待核对，保留名额".into()),
                Review => ("review", "已领取，等待评审".into()),
                Rework => ("rework", "返修中，保留原绑定".into()),
                Active => {
                    let stage = match (task.step, task.phase) {
                        (Step::Claim(Comment), Phase::Confirmed) => "action",
                        _ if stopped || task.phase == Phase::Unknown => "unknown",
                        _ => "running",
                    };
                    (
                        stage,
                        active_reason(
                            task.step,
                            task.phase,
                            task.creation.as_ref()?.result.is_some(),
                            stopped,
                        )
                        .into(),
                    )
                }
            };
            items.push(json!({"number":task.target.ticket.number,"task":task.task_id,"attempt":task.attempt_id,
                "branch":b.branch,"request":task.request_id,"revision":task.revision,"stage":stage,"reason":reason,"occupied":e.status.occupies()}));
        }
        let control =
            control.map(|c| json!({"revision":c.revision,"paused":c.paused,"enabled":enabled}));
        Some(
            json!({"id":first.entry()?.id,"slots":first.entry()?.slots,"used":used,"items":items,"control":control}),
        )
    }

    async fn schedule(
        &self,
        state: AppState,
        login: i64,
        generation: u64,
    ) -> Result<(), StoreError> {
        let p = self
            .registration
            .binding
            .as_ref()
            .ok_or(StoreError::InvalidSchema)?;
        let owner = self.registration.account_id;
        let tasks = state.store.development_tasks();
        let change = |task: &DevelopmentTask, status| {
            state
                .targets
                .with_generation_current(&p.environment_id, generation, || {
                    tasks.batch_transition(owner, task, status)
                })
                .ok_or(StoreError::RequestConflict)?
        };
        while state
            .targets
            .is_generation_current(&p.environment_id, generation)
            && state
                .store
                .is_login_session_valid(login, auth::now_unix_secs())?
        {
            let rows = tasks.batch(owner, p.repo_id)?;
            if let Some(task) = rows.iter().find(|t| t.can_dispatch(&rows)) {
                let ready = timeout(
                    Duration::from_secs(60),
                    self.preflight(&state, p, task, &rows),
                )
                .await;
                let next = ready.ok().flatten().unwrap_or(Blocked);
                let active = match change(task, next) {
                    Ok(updated) if updated.entry().is_some_and(|e| e.status == Active) => updated,
                    Ok(_) => continue,
                    // A switch invalidates even a successful preflight. Only
                    // re-read the queue if no dispatch right was acquired.
                    Err(StoreError::RequestConflict)
                        if tasks
                            .current(owner, &task.task_id)?
                            .as_ref()
                            .and_then(DevelopmentTask::queued)
                            .is_some_and(|e| {
                                Some(e.control) != task.queued().map(|prior| prior.control)
                            }) =>
                    {
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                let result = timeout(
                    Duration::from_secs(90),
                    self.dispatch_batch(&state, login, active),
                )
                .await;
                if !matches!(result, Ok(Some(()))) {
                    let current = tasks
                        .current(owner, &task.task_id)?
                        .ok_or(StoreError::InvalidSchema)?;
                    change(&current, Unverified)?;
                }
                continue;
            }
            let mut waiting = rows
                .iter()
                .any(|t| t.queued().is_some_and(|e| e.control.paused));
            for task in &rows {
                let e = task.entry().ok_or(StoreError::InvalidSchema)?;
                if !e.status.occupies()
                    || task.phase != Phase::Confirmed
                    || task.step != Step::Claim(Comment)
                {
                    continue;
                }
                waiting = true;
                let status = timeout(Duration::from_secs(20), self.completion(task))
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or(Unverified);
                if status != e.status {
                    change(task, status)?;
                }
            }
            if !waiting {
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        Ok(())
    }

    async fn preflight(
        &self,
        state: &AppState,
        p: &WorktreePermit,
        task: &DevelopmentTask,
        rows: &[DevelopmentTask],
    ) -> Option<Status> {
        let b = &task.target.binding;
        for dep in &task.entry()?.dependencies {
            let predecessor = rows.iter().find(|t| t.target.ticket.number == *dep)?;
            let base = &predecessor.target.binding;
            if base.base != b.base
                || base.tree != b.tree
                || self.completion(predecessor).await? != predecessor.entry()?.status
            {
                return None;
            }
        }
        let n = task.target.ticket.number;
        let preview = self
            .registration
            .preview(n as u64, |path| self.get(path))
            .await?;
        if !preview.can_comment
            || preview.ticket["candidate"] != true
            || task.creation.as_ref()?.digest != preview.proof_digest()
        {
            return None;
        }
        let target = self
            .inspect_target(
                state,
                p,
                b.generation,
                n,
                &preview.ticket,
                Some(&b.session_id),
            )
            .await?;
        if target != task.target {
            return None;
        }
        Some(if self.main_matches(b).await? {
            Active
        } else {
            BaseChanged
        })
    }

    async fn main_matches(&self, b: &Binding) -> Option<bool> {
        let p = self.registration.binding.as_ref()?;
        let head = history(
            &p.repo,
            p.repo_id,
            "main",
            self.get("history/main".into()).await?,
        )?;
        Some(head.oid == b.base && head.tree == b.tree)
    }

    pub(super) async fn verify_batch_claim(
        &self,
        state: &AppState,
        login: i64,
        task: &DevelopmentTask,
    ) -> Option<()> {
        let Some(entry) = task.entry() else {
            return Some(());
        };
        let origin = self.batch_origin(state, task)?;
        if entry.status != Active || origin.phase != Phase::Waiting {
            return None;
        }
        let (_, verified, _) = self
            .worktree_result(state, login, origin, WorktreeAction::Lookup)
            .await?;
        (verified && self.main_matches(&task.target.binding).await?).then_some(())
    }

    async fn dispatch_batch(
        &self,
        state: &AppState,
        login: i64,
        task: DevelopmentTask,
    ) -> Option<()> {
        let (task, verified, _) = self
            .worktree_result(state, login, task, WorktreeAction::Create)
            .await?;
        if !verified {
            return None;
        }
        let plan = task.entry()?.claim.clone();
        let claimed = self
            .publish_claim(
                state,
                login,
                task,
                &plan,
                Instant::now() + Duration::from_secs(60),
            )
            .await?
            .ok()?;
        (claimed.step == Step::Claim(Comment) && claimed.phase == Phase::Confirmed).then_some(())
    }

    async fn completion(&self, task: &DevelopmentTask) -> Option<Status> {
        let (status, original) = self.delivery_receipt(task).await?;
        (original == self.checked_claim(task).await?).then_some(status)
    }

    async fn delivery_receipt(&self, task: &DevelopmentTask) -> Option<(Status, Value)> {
        let plan = task.claim.as_ref()?;
        let b = &task.target.binding;
        let receipt = self
            .get(format!("claims/{}/completion", plan.operation(Comment)))
            .await?;
        let status = match receipt["state"].as_str()? {
            "review" => Review,
            "rework" => Rework,
            "released" => Released,
            "merged" => {
                verify_merge(
                    &plan.repo,
                    task.target.ticket.repository_id,
                    &b.base,
                    receipt["merge_commit"].as_str()?,
                    receipt["merge_tree"].as_str()?,
                    |path| self.get(path),
                )
                .await?
            }
            _ => return None,
        };
        let mut expected = json!({"state":receipt["state"],"base":b.base,"tree":b.tree,"branch":b.branch,
            "claim":receipt["claim"]});
        if let Merged { commit, tree } = &status {
            expected["accepted"] = json!(true);
            expected["merge_commit"] = json!(commit);
            expected["merge_tree"] = json!(tree);
        }
        if receipt != expected {
            return None;
        }
        Some((status, receipt["claim"].clone()))
    }

    async fn checked_claim(&self, task: &DevelopmentTask) -> Option<Value> {
        let plan = task.claim.as_ref()?;
        for effect in [Assign, AddProgress, RemoveReady] {
            if task.step == Step::Claim(effect) {
                break;
            }
            if self
                .get(format!("claims/{}", plan.operation(effect)))
                .await?
                != self.command(task, plan, effect)?
            {
                return None;
            }
        }
        self.readback(task).await
    }
}

#[derive(serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Commit {
    repo: String,
    repo_id: i64,
    oid: String,
    tree: String,
    parent: Option<String>,
}

fn history(repo: &str, id: i64, key: &str, value: Value) -> Option<Commit> {
    let commit: Commit = serde_json::from_value(value).ok()?;
    let valid = |oid: &str| {
        matches!(oid.len(), 40 | 64)
            && oid.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
            && !oid.bytes().all(|b| b == b'0')
    };
    (commit.repo == repo
        && commit.repo_id == id
        && (key == "main" || key == commit.oid)
        && valid(&commit.oid)
        && valid(&commit.tree)
        && commit.tree.len() == commit.oid.len()
        && commit
            .parent
            .as_ref()
            .is_none_or(|p| valid(p) && p.len() == commit.oid.len()))
    .then_some(commit)
}

// Follow a bounded first-parent chain from a separately read branch tip.
// A completion flag, a closed ticket or the approved input alone proves nothing.
async fn verify_merge<F: Future<Output = Option<Value>>>(
    repo: &str,
    id: i64,
    base: &str,
    commit: &str,
    tree: &str,
    get: impl Fn(String) -> F,
) -> Option<Status> {
    if commit == base || commit.len() != base.len() {
        return None;
    }
    let main = || async { history(repo, id, "main", get("history/main".into()).await?) };
    let tip = main().await?;
    let mut current = &tip;
    let mut ancestor;
    for _ in 0..16 {
        if current.oid == commit {
            return (current.tree == tree && main().await? == tip).then(|| Merged {
                commit: commit.into(),
                tree: tree.into(),
            });
        }
        let key = current.parent.as_ref()?;
        ancestor = history(repo, id, key, get(format!("history/{key}")).await?)?;
        current = &ancestor;
    }
    None
}

#[tokio::test]
async fn batch_needs_the_accepted_commit_and_tree_in_current_main_history() {
    let base = "a".repeat(40);
    let commit = "b".repeat(40);
    let tree = "c".repeat(40);
    let tip = "d".repeat(40);
    let get = |path: String| {
        let data = match path.as_str() {
            "history/main" => {
                json!({"repo":"a/b","repo_id":7,"oid":tip,"tree":tree,"parent":commit})
            }
            s if s == format!("history/{commit}") => {
                json!({"repo":"a/b","repo_id":7,"oid":commit,"tree":tree,"parent":null})
            }
            _ => Value::Null,
        };
        async move { Some(data) }
    };
    for (sha, version, valid) in [
        (&commit, &tree, true),
        (&base, &tree, false),
        (&commit, &base, false),
    ] {
        let proof = verify_merge("a/b", 7, &base, sha, version, get).await;
        assert_eq!(proof.is_some(), valid);
    }
    assert!(
        verify_merge("a/b", 7, &commit, &commit, &tree, get)
            .await
            .is_none()
    );
    assert!(
        verify_merge("a/b", 8, &base, &commit, &tree, get)
            .await
            .is_none()
    );
}
