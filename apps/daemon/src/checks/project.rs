//! An independently configured executor. Only the verified file copy and
//! preinstalled offline runtime cross into the new mount and PID namespaces.
use super::*;
use crate::git::GitService;
use clowder_protocol::{CheckReport, CheckResult, PROJECT_CHECK, ProjectCheck, WorktreePermit};
use std::io::{Read, pipe};
use std::os::unix::fs::DirBuilderExt;
use tokio::sync::watch;

struct InputCopy(PathBuf);
impl Drop for InputCopy {
    fn drop(&mut self) {
        if std::fs::remove_dir_all(&self.0).is_err() {
            eprintln!("本次检查的私有副本未能清理，请在本机核对。");
        }
    }
}

impl GitService {
    pub fn run_project_check(
        &self,
        local: &WorktreePermit,
        request: &ProjectCheck,
        generation: Option<u64>,
        state: &Path,
        cancelled: watch::Receiver<bool>,
        lookup: Option<u64>,
    ) -> Option<CheckReport> {
        let probe = &request.probe;
        let mut current = probe.clone();
        if let Some(generation) = lookup {
            current.generation = generation;
        }
        self.verify_probe(local, &current, generation)?;
        if request.recipe != PROJECT_CHECK
            || state.starts_with(&local.project)
            || Path::new(&local.project).starts_with(state)
            || !clowder_protocol::is_valid_chat_request_id(&request.task_id)
            || !clowder_protocol::is_valid_chat_request_id(&request.attempt_id)
        {
            return None;
        }
        let check = Check {
            operation_id: probe.request_id.clone(),
            task_id: request.task_id.clone(),
            attempt_id: request.attempt_id.clone(),
            revision: request.revision,
            authorization_revision: request.authority,
            binding: FileSessionBinding {
                account: local.username.clone(),
                session_id: local.session_id.clone(),
                environment_id: local.environment_id.clone(),
                instance_id: local.instance_id.clone(),
                system_account: local.system_account.clone(),
                connection_generation: probe.generation,
                root: local.directory.clone(),
            },
            candidate: Candidate {
                branch: local.branch.clone(),
                head: request.version.head.clone(),
                tree: request.version.tree.clone(),
                manifest: Some(request.version.manifest.clone()),
                common: local.common_dir.clone().into(),
                directories: local.directories[1..].try_into().ok()?,
                uid: local.uid,
                justfile: None,
            },
            recipe: Recipe::ProjectV1,
        };
        if lookup.is_some() {
            let receipt = recorded(state, &check)?;
            return receipt.project;
        }
        let checks = LocalChecks::open(state, &check).ok()?;
        let receipt = checks
            .run_with(&check, |receipt| {
                let path = state.join(format!("input-{}", check.operation_id));
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&path)
                    .map_err(|_| Error::Storage)?;
                let copy = InputCopy(path);
                let matches = |destination| {
                    self.matches_project_input(
                        local,
                        probe,
                        generation,
                        &request.version,
                        destination,
                    )
                };
                if matches(Some(&copy.0)) != Some(true)
                    || !recipe(&copy.0)
                    || *cancelled.borrow()
                    || cancelled.has_changed().is_err()
                {
                    receipt.outcome = Outcome::NotRun;
                    receipt.project = Some(receipt.report(CheckResult::NotRun));
                    return Ok(());
                }
                checks.observe_project(receipt, &state.join("check-root"), &copy.0, || {
                    matches(None)
                })
            })
            .ok()?;
        receipt.project
    }
}

impl Receipt {
    fn report(&self, result: CheckResult) -> CheckReport {
        CheckReport {
            result,
            started_ms: self.started_ms,
            ended_ms: self.ended_ms,
            elapsed_ms: self.elapsed_ms,
            exit_code: self.exit_code,
            summary: Default::default(),
        }
    }
}

fn recipe(root: &Path) -> bool {
    [
        (
            "justfile",
            include_bytes!("../../../../justfile").as_slice(),
        ),
        (
            "scripts/check.sh",
            include_bytes!("../../../../scripts/check.sh").as_slice(),
        ),
        (
            "scripts/cargo-cache.sh",
            include_bytes!("../../../../scripts/cargo-cache.sh").as_slice(),
        ),
    ]
    .iter()
    .all(|(path, expected)| std::fs::read(root.join(path)).as_deref().ok() == Some(*expected))
}

pub(crate) fn sandbox_base(runtime: &Path, input: &Path, status: i32) -> Command {
    let mut cmd = Command::new("/usr/bin/bwrap");
    cmd.env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .args([
            "--unshare-all",
            "--unshare-user",
            "--disable-userns",
            "--new-session",
            "--die-with-parent",
            "--clearenv",
            "--hostname",
            "check",
            "--ro-bind",
        ])
        .arg(runtime)
        .args([
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--tmpfs",
            "/tmp",
            "--ro-bind",
        ])
        .arg(input)
        .args([
            "/work",
            "--chdir",
            "/work",
            "--setenv",
            "PATH",
            "/usr/bin:/bin",
            "--setenv",
            "HOME",
            "/tmp",
            "--setenv",
            "CI",
            "1",
            "--setenv",
            "NO_COLOR",
            "1",
            "--setenv",
            "CARGO_NET_OFFLINE",
            "true",
            "--setenv",
            "CARGO_TARGET_DIR",
            "/tmp/target",
            "--json-status-fd",
        ])
        .arg(status.to_string());
    // SAFETY: only async-signal-safe calls. bwrap consumes the independent
    // status channel and closes it before exec of the untrusted process.
    unsafe {
        cmd.pre_exec(move || {
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) != 0
                || libc::fcntl(status, libc::F_SETFD, 0) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd
}

fn sandbox(runtime: &Path, input: &Path, status: i32) -> Command {
    let mut cmd = sandbox_base(runtime, input, status);
    cmd.args([
        "--",
        "/usr/bin/just",
        "--justfile",
        "/work/justfile",
        "check",
    ]);
    cmd
}

pub(crate) fn inner_code(status: impl Read) -> Option<i32> {
    let mut text = String::new();
    status.take(4096).read_to_string(&mut text).ok()?;
    let mut records = text.lines();
    let start = serde_json::from_str::<serde_json::Value>(records.next()?).ok()?;
    start["child-pid"].as_u64().filter(|p| *p > 0)?;
    let end = serde_json::from_str::<serde_json::Value>(records.next()?).ok()?;
    let code = end["exit-code"].as_u64()?;
    (records.next().is_none() && code <= 125).then_some(code as i32)
}

impl LocalChecks {
    fn observe_project(
        &self,
        receipt: &mut Receipt,
        runtime: &Path,
        copy: &Path,
        verify: impl FnOnce() -> Option<bool>,
    ) -> Result<(), Error> {
        let root = pin(runtime)?;
        let invalid = |_| Error::Unverified;
        let (events, observer) = pipe().map_err(invalid)?;
        let (output, writer) = pipe().map_err(invalid)?;
        root.verify_unchanged().map_err(|_| Error::Unverified)?;
        let start = Instant::now();
        let mut child = sandbox(runtime, copy, observer.as_raw_fd())
            .stdout(writer.try_clone().map_err(invalid)?)
            .stderr(writer)
            .spawn()
            .map_err(invalid)?;
        drop(observer);
        receipt.started_ms = Some(now());
        receipt.pid = Some(child.id());
        receipt.outcome = Outcome::Running;
        let saved = self.store(receipt);
        let summary = summary::read(output);
        let status = child.wait().map_err(invalid)?;
        receipt.ended_ms = Some(now());
        receipt.elapsed_ms = Some(start.elapsed().as_millis() as u64);
        receipt.signal = status.signal();
        receipt.exit_code = inner_code(events).filter(|code| Some(*code) == status.code());
        saved?;
        let unchanged = verify();
        let mut report = receipt.report(CheckResult::Incomplete);
        report.summary = summary.map_err(invalid)?;
        receipt.outcome = settle(&mut report, unchanged, copy);
        receipt.project = Some(report);
        Ok(())
    }
}

pub(super) fn settle(report: &mut CheckReport, unchanged: Option<bool>, copy: &Path) -> Outcome {
    let Some(code) = report.exit_code else {
        return Outcome::NeedsVerification;
    };
    match unchanged {
        None => {
            report.result = CheckResult::Unknown;
            return Outcome::NeedsVerification;
        }
        Some(false) => report.result = CheckResult::Changed,
        Some(true) => {
            report.result = CheckResult::Finished;
            for unit in clowder_protocol::RUST_UNITS
                .iter()
                .chain(clowder_protocol::NODE_UNITS)
            {
                let manifest = if clowder_protocol::RUST_UNITS.contains(unit) {
                    "Cargo.toml"
                } else {
                    "package.json"
                };
                if copy.join(unit).join(manifest).exists()
                    != report.summary.suites.iter().any(|s| s.unit == *unit)
                {
                    report.summary.incomplete = true;
                }
            }
            if !report.valid() {
                report.result = CheckResult::Incomplete;
            }
        }
    }
    Outcome::Exited(code)
}

pub(crate) fn record_commit(
    request: &clowder_protocol::CommitRequest,
    state: &Path,
    execute: impl FnOnce(&Path) -> Option<clowder_protocol::CommitReport>,
) -> Option<clowder_protocol::CommitReport> {
    use clowder_protocol::CommitResult;
    let intent = request.intent.as_ref()?;
    let probe = &request.target.probe;
    let local = &probe.permit;
    if state.starts_with(&local.project)
        || Path::new(&local.project).starts_with(state)
        || !clowder_protocol::is_valid_chat_request_id(&intent.task_id)
        || !clowder_protocol::is_valid_chat_request_id(&intent.attempt_id)
    {
        return None;
    }
    let check = Check {
        operation_id: probe.request_id.clone(),
        task_id: intent.task_id.clone(),
        attempt_id: intent.attempt_id.clone(),
        revision: intent.revision,
        authorization_revision: intent.authority,
        binding: FileSessionBinding {
            account: local.username.clone(),
            session_id: local.session_id.clone(),
            environment_id: local.environment_id.clone(),
            instance_id: local.instance_id.clone(),
            system_account: local.system_account.clone(),
            connection_generation: probe.generation,
            root: local.directory.clone(),
        },
        candidate: Candidate {
            branch: local.branch.clone(),
            head: request.target.head.clone(),
            tree: intent.plan.tree.clone(),
            manifest: Some(format!(
                "{:x}",
                Sha256::digest(serde_json::to_vec(request).ok()?)
            )),
            common: local.common_dir.clone().into(),
            directories: local.directories[1..].try_into().ok()?,
            uid: local.uid,
            justfile: None,
        },
        recipe: Recipe::CommitV1,
    };
    let checks = LocalChecks::open(state, &check).ok()?;
    checks
        .run_with(&check, |receipt| {
            let path = state.join(format!("commit-{}", check.operation_id));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .map_err(|_| Error::Storage)?;
            let copy = InputCopy(path);
            receipt.outcome = Outcome::Running;
            receipt.started_ms = Some(now());
            checks.store(receipt)?;
            let report = execute(&copy.0).ok_or(Error::Unverified)?;
            receipt.started_ms = Some(report.started_ms);
            receipt.ended_ms = Some(report.ended_ms);
            receipt.exit_code = report.exit_code;
            receipt.outcome = match report.result {
                CommitResult::Unknown => Outcome::NeedsVerification,
                _ => report.exit_code.map_or(Outcome::NotRun, Outcome::Exited),
            };
            receipt.commit = Some(report);
            Ok(())
        })
        .ok()?
        .commit
}

pub(crate) fn record_push(
    request: &clowder_protocol::PushRequest,
    state: &Path,
    execute: impl FnOnce(&Path) -> Option<clowder_protocol::PushReport>,
) -> Option<clowder_protocol::PushReport> {
    use clowder_protocol::{PushAction, PushResult};
    let intent = &request.intent;
    let local = &request.probe.permit;
    if state.starts_with(&local.project) || Path::new(&local.project).starts_with(state) {
        return None;
    }
    let check = Check {
        operation_id: intent.operation_id.clone(),
        task_id: intent.task_id.clone(),
        attempt_id: intent.attempt_id.clone(),
        revision: intent.revision,
        authorization_revision: intent.authority,
        binding: FileSessionBinding {
            account: local.username.clone(),
            session_id: local.session_id.clone(),
            environment_id: local.environment_id.clone(),
            instance_id: local.instance_id.clone(),
            system_account: local.system_account.clone(),
            connection_generation: intent.generation,
            root: local.directory.clone(),
        },
        candidate: Candidate {
            branch: local.branch.clone(),
            head: intent.version.head.clone(),
            tree: intent.version.tree.clone(),
            manifest: Some(format!(
                "{:x}",
                Sha256::digest(serde_json::to_vec(&(intent, local)).ok()?)
            )),
            common: local.common_dir.clone().into(),
            directories: local.directories[1..].try_into().ok()?,
            uid: local.uid,
            justfile: None,
        },
        recipe: Recipe::PushV1,
    };

    if request.action == PushAction::Lookup {
        return recorded(state, &check)?.push;
    }
    if request.action != PushAction::Publish {
        return None;
    }
    let checks = LocalChecks::open(state, &check).ok()?;
    approved_history(&checks, intent)?;
    checks
        .run_with(&check, |receipt| {
            let path = state.join(format!("push-{}", check.operation_id));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .map_err(|_| Error::Storage)?;
            let copy = InputCopy(path);
            receipt.outcome = Outcome::Running;
            receipt.started_ms = Some(now());
            checks.store(receipt)?;
            let report = execute(&copy.0).ok_or(Error::Unverified)?;
            receipt.started_ms = Some(report.started_ms);
            receipt.ended_ms = Some(report.ended_ms);
            receipt.exit_code = report.git_exit;
            receipt.outcome = match report.result {
                PushResult::Unknown => Outcome::NeedsVerification,
                _ => report.git_exit.map_or(Outcome::NotRun, Outcome::Exited),
            };
            receipt.push = Some(report);
            Ok(())
        })
        .ok()?
        .push
}

// Check the independent local journal while holding the slot. A valid
// version on disk, even with a matching remote, does not prove ownership.
fn approved_history(checks: &LocalChecks, intent: &clowder_protocol::PushIntent) -> Option<()> {
    let check = &checks.approved;
    let journal = checks.journal().ok()?;
    let mut rows = journal
        .db
        .prepare(
            "SELECT receipt FROM checks WHERE account=? AND task=? AND revision<?
         AND (receipt->>'$.commit.result'='committed' OR receipt->>'$.push.result'='pushed')
         ORDER BY revision DESC",
        )
        .ok()?;
    let mut history = rows
        .query(params![
            check.binding.account,
            check.task_id,
            i64::try_from(check.revision).ok()?
        ])
        .ok()?;
    let mut committed = false;
    let mut expected = None;
    while let Some(row) = history.next().ok()? {
        let prior: Receipt = serde_json::from_str(&row.get::<_, String>(0).ok()?).ok()?;
        let p = &prior.check;
        if p.attempt_id != check.attempt_id {
            continue;
        }
        if p.binding != check.binding
            || p.authorization_revision != check.authorization_revision
            || p.candidate.branch != check.candidate.branch
            || p.candidate.common != check.candidate.common
            || p.candidate.directories != check.candidate.directories
            || prior.outcome != Outcome::Exited(0)
        {
            return None;
        }
        if !committed && let Some(report) = prior.commit {
            if report.head.as_ref() != Some(&intent.version.head)
                || report.parent.as_ref() != Some(&intent.base)
                || report.tree.as_ref() != Some(&intent.version.tree)
            {
                return None;
            }
            committed = true;
        }
        if let Some(report) = prior.push {
            expected = Some(report.remote?.head?);
            break;
        }
    }
    (committed && expected == intent.expected).then_some(())
}

fn recorded(state: &Path, check: &Check) -> Option<Receipt> {
    // An explicit lookup may use a new connection but cannot reserve a
    // slot, create a journal, or change the original execution record.
    let db = Connection::open_with_flags(
        state.join("checks.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    let raw: String = db
        .query_row(
            "SELECT receipt FROM checks WHERE account=? AND operation=?",
            params![check.binding.account, check.operation_id],
            |r| r.get(0),
        )
        .ok()?;
    let receipt: Receipt = serde_json::from_str(&raw).ok()?;
    (receipt.check == *check).then_some(receipt)
}

pub(crate) fn record_worktree(
    request: &clowder_protocol::WorktreeRequest,
    state: &Path,
    execute: impl FnOnce(&mut dyn FnMut() -> Option<()>) -> Option<clowder_protocol::WorktreeResult>,
) -> Option<clowder_protocol::WorktreeResult> {
    use clowder_protocol::{WorktreeAction, WorktreeResult};
    let check = worktree_check(request, state)?;
    if request.action == WorktreeAction::Lookup {
        // A running writer has already recorded a possible partial result.
        // Wait for a later lookup before treating that marker as durable.
        let reader = directory(&pin(state).ok()?).ok()?;
        reader.try_lock_shared().ok()?;
        return recorded(state, &check)?.creation;
    }
    if request.action != WorktreeAction::Create {
        return None;
    }
    let checks = LocalChecks::open(state, &check).ok()?;
    checks
        .run_with(&check, |receipt| {
            receipt.started_ms = Some(now());
            let result = execute(&mut || {
                // From here on a crash may leave resources. Keep the slot.
                receipt.creation = Some(WorktreeResult::Partial);
                receipt.outcome = Outcome::Running;
                checks.store(receipt).ok()
            })
            .ok_or(Error::Unverified)?;
            receipt.ended_ms = Some(now());
            receipt.creation = Some(result);
            if matches!(result, WorktreeResult::Created { .. }) {
                receipt.birthmarks = birthmarks(&check);
            }
            receipt.outcome = match result {
                WorktreeResult::Created { .. } => Outcome::Exited(0),
                WorktreeResult::Conflict => Outcome::NotRun,
                WorktreeResult::Partial => Outcome::NeedsVerification,
            };
            Ok(())
        })
        .ok()?
        .creation
}

fn worktree_check(request: &clowder_protocol::WorktreeRequest, state: &Path) -> Option<Check> {
    let intent = request.intent.as_ref()?;
    let local = &request.probe.permit;
    if state.starts_with(&local.project) || Path::new(&local.project).starts_with(state) {
        return None;
    }
    let (_, name) = request.grant.target(local.repo_id, request.number)?;
    let check = Check {
        operation_id: intent.operation_id.clone(),
        task_id: intent.task_id.clone(),
        attempt_id: intent.attempt_id.clone(),
        revision: 1,
        authorization_revision: intent.authority,
        binding: FileSessionBinding {
            account: local.username.clone(),
            session_id: local.session_id.clone(),
            environment_id: local.environment_id.clone(),
            instance_id: local.instance_id.clone(),
            system_account: local.system_account.clone(),
            connection_generation: intent.generation,
            root: format!("{}/{name}", local.project),
        },
        candidate: Candidate {
            branch: name,
            head: intent.base.head.clone(),
            tree: intent.base.tree.clone(),
            manifest: Some(format!(
                "{:x}",
                Sha256::digest(
                    serde_json::to_vec(&(intent, local, &request.grant, request.number)).ok()?
                )
            )),
            common: local.common_dir.clone().into(),
            directories: local.directories[1..].try_into().ok()?,
            uid: local.uid,
            justfile: None,
        },
        recipe: Recipe::WorktreeV1,
    };
    Some(check)
}

// Device/inode pairs alone can be reused after the owner removes a directory.
// Old receipts or filesystems without birth times cannot authorize removal.
fn birthmarks(check: &Check) -> Option<[SystemTime; 3]> {
    let work = Path::new(&check.binding.root);
    let meta = check
        .candidate
        .common
        .join("worktrees")
        .join(&check.candidate.branch);
    let work = directory(&pin(work).ok()?).ok()?;
    let meta = directory(&pin(&meta).ok()?).ok()?;
    let pointer = format!("/proc/self/fd/{}/.git", work.as_raw_fd());
    Some([
        work.metadata().ok()?.created().ok()?,
        meta.metadata().ok()?.created().ok()?,
        std::fs::symlink_metadata(pointer).ok()?.created().ok()?,
    ])
}

pub(crate) fn release_worktree(
    request: &clowder_protocol::ReleaseRequest,
    state: &Path,
    inspect: impl FnOnce() -> Option<(clowder_protocol::ReleaseStatus, Option<u64>)>,
) -> Option<(clowder_protocol::ReleaseStatus, Option<u64>)> {
    use clowder_protocol::{ReleaseAction, ReleaseStatus, WorktreeResult};
    let create = worktree_check(&request.creation, state)?;
    let owned = || {
        let record = recorded(state, &create)?;
        if record.creation
            != Some(WorktreeResult::Created {
                worktree: request.worktree,
                git_dir: request.git_dir,
            })
            || record.outcome != Outcome::Exited(0)
            || record.birthmarks? != birthmarks(&create)?
        {
            return None;
        }
        Some(())
    };
    let read = || {
        let root = directory(&pin(state).ok()?).ok()?;
        root.try_lock_shared().ok()?;
        Some(root)
    };
    let intent = match &request.action {
        ReleaseAction::Inspect => {
            let _lock = read()?;
            owned()?;
            return inspect();
        }
        ReleaseAction::Remove(intent) | ReleaseAction::Lookup(intent) => intent,
    };
    if !intent.version.valid()
        || intent.version.head == create.candidate.head
        || !clowder_protocol::is_valid_sha256_hex(&intent.delivery)
        || intent.authority != create.authorization_revision
        || intent.generation != create.binding.connection_generation
        || intent.revision <= 1
    {
        return None;
    }
    let mut check = create.clone();
    check.recipe = Recipe::ReleaseV1;
    check.operation_id.clone_from(&intent.operation);
    check.revision = intent.revision;
    check.candidate.directories[0] = request.worktree;
    check.candidate.directories[1] = request.git_dir;
    check.candidate.head.clone_from(&intent.version.head);
    check.candidate.tree.clone_from(&intent.version.tree);
    check.candidate.manifest = Some(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(&create, intent)).ok()?)
    ));
    let receipt = if matches!(request.action, ReleaseAction::Lookup(_)) {
        let _lock = read()?;
        recorded(state, &check)?
    } else {
        let checks = LocalChecks::open(state, &check).ok()?;
        if checks.lookup(&check).ok()?.is_none() {
            owned()?
        }
        checks
            .run_with(&check, |receipt| {
                receipt.started_ms = Some(now());
                owned().ok_or(Error::Unverified)?;
                if !matches!(inspect(), Some((ReleaseStatus::Removed, _))) {
                    return Err(Error::Unverified);
                }
                receipt.ended_ms = Some(now());
                receipt.outcome = Outcome::Exited(0);
                Ok(())
            })
            .ok()?
    };
    (receipt.outcome == Outcome::Exited(0) && receipt.ended_ms.is_some())
        .then_some((ReleaseStatus::Removed, None))
}
