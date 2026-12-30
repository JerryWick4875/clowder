use super::*;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::PathBuf;

fn run_git_setup(dir: &Path, args: &[&str]) {
    assert!(
        Command::new("/usr/bin/git")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap()
            .status
            .success()
    );
}

fn fixture() -> (tempfile::TempDir, PathBuf, Check) {
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let main = dir.path().join("main");
    let work = dir.path().join("work");
    std::fs::create_dir(&main).unwrap();
    run_git_setup(&main, &["init", "-b", "main"]);
    std::fs::write(main.join("justfile"), "check:\n  true\n").unwrap();
    run_git_setup(&main, &["add", "justfile"]);
    run_git_setup(&main, &["commit", "-m", "base"]);
    run_git_setup(&main, &["worktree", "add", "-b", "trial", "../work"]);
    let request = Check {
        operation_id: "check-000000000001".into(),
        task_id: "task".into(),
        attempt_id: "attempt".into(),
        revision: 1,
        authorization_revision: 1,
        binding: FileSessionBinding {
            account: "owner".into(),
            session_id: "session".into(),
            environment_id: "device".into(),
            instance_id: "instance".into(),
            system_account: current_system_account().unwrap(),
            connection_generation: 1,
            root: work.to_str().unwrap().into(),
        },
        candidate: Candidate::inspect(&work, &main.join(".git")).unwrap(),
        recipe: Recipe::JustfileV1,
    };
    let state = dir.path().join("state");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&state)
        .unwrap();
    (dir, state, request)
}

#[test]
fn operation_receipt_survives_reopen_and_replay_without_rerunning() {
    let (_dir, state, request) = fixture();
    let checks = LocalChecks::open(&state, &request).unwrap();
    let receipt = checks.run(&request).unwrap();
    assert_eq!(receipt.outcome, Outcome::Exited(0));
    assert_eq!(receipt.check, request);
    assert_eq!(receipt.exit_code, Some(0));
    assert!(receipt.started_ms.is_some() && receipt.ended_ms.is_some());
    drop(checks);
    let checks = LocalChecks::open(&state, &request).unwrap();
    assert_eq!(checks.lookup(&request).unwrap(), Some(receipt.clone()));
    assert_eq!(checks.run(&request).unwrap(), receipt);
}

fn wait_for_start(checks: &LocalChecks, check: &Check) -> Receipt {
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(current) = checks.lookup(check).unwrap()
            && current.outcome != Outcome::Starting
        {
            assert_eq!(current.outcome, Outcome::Running);
            return current;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("check never started");
}

#[test]
fn waiter_exit_does_not_release_the_slot_or_settle_the_child() {
    let (_dir, state, mut request) = fixture();
    request.recipe = Recipe::QuietV1;
    let checks = LocalChecks::open(&state, &request).unwrap();
    std::thread::scope(|scope| {
        let observer = scope.spawn(|| checks.run(&request).unwrap());
        let running = wait_for_start(&checks, &request);
        checks.waiter_left(&request, Waiter::Exited(143)).unwrap();
        let replay = checks.run(&request).unwrap();
        assert_eq!(replay.outcome, Outcome::Running);
        assert_eq!(replay.pid, running.pid);
        assert!(replay.ended_ms.is_none());
        assert!(matches!(
            LocalChecks::open(&state, &request),
            Err(Error::Reserved)
        ));
        // SAFETY: this fixture owns the unreaped, long-running sleep.
        assert_eq!(
            unsafe { libc::kill(running.pid.unwrap() as i32, libc::SIGTERM) },
            0
        );
        let done = observer.join().unwrap();
        assert_eq!(done.outcome, Outcome::NeedsVerification);
        assert_eq!(done.signal, Some(libc::SIGTERM));
        assert_eq!(done.waiter.unwrap().1, Waiter::Exited(143));
    });
    drop(checks);
    request.operation_id.push('x');
    request.revision += 1;
    let next = LocalChecks::open(&state, &request).unwrap();
    assert_eq!(next.run(&request), Err(Error::Reserved));
}

#[test]
fn only_the_approved_binding_revision_candidate_and_recipe_can_run_or_read() {
    let (_dir, state, request) = fixture();
    let checks = LocalChecks::open(&state, &request).unwrap();
    for change in [
        (|check: &mut Check| check.binding.account.push('x')) as fn(&mut Check),
        |check| check.attempt_id.push('x'),
        |check| check.task_id.push('x'),
        |check| check.binding.connection_generation += 1,
        |check| check.authorization_revision += 1,
        |check| check.binding.instance_id.push('x'),
        |check| check.candidate.tree.clear(),
        |check| check.recipe = Recipe::QuietV1,
    ] {
        let mut different = request.clone();
        change(&mut different);
        assert_eq!(checks.run(&different), Err(Error::Unverified));
        assert_eq!(checks.lookup(&different), Ok(None));
    }
    assert_eq!(checks.lookup(&request), Ok(None));
    std::fs::write(Path::new(&request.binding.root).join("extra"), "changed").unwrap();
    let stale = checks.run(&request).unwrap();
    assert_eq!(stale.outcome, Outcome::NeedsVerification);
    assert_eq!(stale.pid, None);
    drop(checks);
    let mut replacement = request.clone();
    replacement.task_id.push('x');
    let other = LocalChecks::open(&state, &replacement).unwrap();
    assert_eq!(other.run(&replacement), Err(Error::Unverified));
}

#[test]
fn nonzero_inner_exit_survives_a_late_disconnect() {
    let (_dir, state, mut request) = fixture();
    let root = Path::new(&request.binding.root);
    std::fs::write(root.join("justfile"), []).unwrap();
    run_git_setup(root, &["commit", "-am", "empty"]);
    request.candidate = Candidate::inspect(root, &request.candidate.common).unwrap();
    let checks = LocalChecks::open(&state, &request).unwrap();
    let receipt = checks.run(&request).unwrap();
    assert_eq!(receipt.outcome, Outcome::Exited(1));
    checks.waiter_left(&request, Waiter::Disconnected).unwrap();
    assert_eq!(
        checks.lookup(&request).unwrap().unwrap().outcome,
        Outcome::Exited(1)
    );
}

#[test]
fn hidden_worktree_changes_cannot_be_checked_as_the_approved_tree() {
    let (_dir, state, request) = fixture();
    let root = Path::new(&request.binding.root);
    run_git_setup(root, &["update-index", "--assume-unchanged", "justfile"]);
    std::fs::write(root.join("justfile"), "different").unwrap();
    let checks = LocalChecks::open(&state, &request).unwrap();
    let receipt = checks.run(&request).unwrap();
    assert_eq!(receipt.outcome, Outcome::NeedsVerification);
    assert_eq!(receipt.pid, None);
}

#[test]
fn git_clean_input_still_requires_the_approved_bytes_and_mode() {
    let (dir, state, mut request) = fixture();
    let root = Path::new(&request.binding.root);
    let path = root.join("justfile");
    std::fs::write(
        root.join(".gitattributes"),
        "justfile working-tree-encoding=UTF-16\n",
    )
    .unwrap();
    std::fs::write(&path, []).unwrap();
    run_git_setup(root, &["add", ".gitattributes", "justfile"]);
    run_git_setup(root, &["commit", "-m", "empty UTF-16 input"]);
    request.candidate = Candidate::inspect(root, &request.candidate.common).unwrap();

    // Both the BOM and the change in owner write permission are invisible to Git.
    std::fs::write(&path, [255, 254]).unwrap();
    let receipt = LocalChecks::open(&state, &request)
        .unwrap()
        .run(&request)
        .unwrap();
    assert_eq!(
        (receipt.outcome, receipt.pid),
        (Outcome::NeedsVerification, None)
    );

    std::fs::write(&path, []).unwrap();
    request.candidate = Candidate::inspect(root, &request.candidate.common).unwrap();
    let mode = path.metadata().unwrap().mode();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode ^ 0o200)).unwrap();
    let other = dir.path().join("other");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&other)
        .unwrap();
    let receipt = LocalChecks::open(&other, &request)
        .unwrap()
        .run(&request)
        .unwrap();
    assert_eq!(
        (receipt.outcome, receipt.pid),
        (Outcome::NeedsVerification, None)
    );
}

#[test]
fn a_lost_terminal_write_keeps_the_slot_and_never_reports_a_live_child() {
    let (_dir, state, mut request) = fixture();
    let checks = LocalChecks::open(&state, &request).unwrap();
    let fault = Connection::open(state.join("checks.sqlite")).unwrap();
    fault
        .execute_batch(
            "CREATE TRIGGER fail_finish BEFORE UPDATE OF receipt ON checks
        WHEN new.reserved=0 BEGIN SELECT RAISE(ABORT, 'storage error'); END;",
        )
        .unwrap();
    assert_eq!(checks.run(&request), Err(Error::Storage));
    fault.execute_batch("DROP TRIGGER fail_finish").unwrap();
    let current = checks.lookup(&request).unwrap().unwrap();
    assert_eq!(current.outcome, Outcome::NeedsVerification);
    assert_eq!(checks.run(&request).unwrap(), current);
    drop(checks);
    let reopened = LocalChecks::open(&state, &request).unwrap();
    assert_eq!(
        reopened.lookup(&request).unwrap().unwrap().outcome,
        Outcome::NeedsVerification
    );
    drop(reopened);
    request.operation_id.push('x');
    request.revision += 1;
    assert_eq!(
        LocalChecks::open(&state, &request).unwrap().run(&request),
        Err(Error::Reserved)
    );
}

#[test]
fn project_summary_keeps_counts_and_first_failed_step_without_raw_output() {
    let log = b"==> apps/daemon: cargo test\n\
    test result: ok. 4 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\
    test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s\n\
    FAIL: apps/daemon: cargo test\n==> apps/web: npm run test\n Tests  3 passed | 1 skipped (4)\n\
    FAIL: private message\n";
    let report = summary::read(&log[..]).unwrap();
    assert_eq!(report.suites.len(), 2);
    let first = &report.suites[0];
    assert_eq!(
        (&*first.unit, first.passed, first.failed, first.ignored),
        ("apps/daemon", 5, 1, 1)
    );
    assert_eq!(report.suites[1].ignored, 1);
    assert_eq!(
        report.first_failure.as_deref(),
        Some("apps/daemon: cargo test")
    );
    assert!(!serde_json::to_string(&report).unwrap().contains("private"));
}

#[test]
fn unavailable_final_inspection_keeps_the_slot_and_observed_exit() {
    use clowder_protocol::{CheckReport, CheckResult};
    let mut report = CheckReport {
        result: CheckResult::Incomplete,
        started_ms: Some(1),
        ended_ms: Some(2),
        elapsed_ms: Some(1),
        exit_code: Some(0),
        summary: summary::read(&b"==> apps/web: npm run test\n Tests  3 passed (3)\n"[..]).unwrap(),
    };
    let mut expected = report.clone();
    expected.result = CheckResult::Unknown;
    assert_eq!(
        project::settle(&mut report, None, Path::new(".")),
        Outcome::NeedsVerification
    );
    assert_eq!(report, expected);
    assert!(report.valid());
    assert_eq!(
        project::settle(&mut report, Some(false), Path::new(".")),
        Outcome::Exited(0)
    );
    assert_eq!(report.result, CheckResult::Changed);
}

#[test]
fn successful_exit_with_missing_conflicting_or_truncated_counts_needs_review() {
    use clowder_protocol::{CheckReport, CheckResult};
    let mut report = CheckReport {
        result: CheckResult::Finished,
        started_ms: Some(1),
        ended_ms: Some(2),
        elapsed_ms: Some(1),
        exit_code: Some(0),
        summary: Default::default(),
    };
    for raw in [
        "all checks passed",
        "==> apps/web: npm run test\n Tests  2 passed (3)",
        "==> apps/web: npm run test\n Tests  1 failed | 1 passed (2)",
        "==> apps/secret: npm run test\n Tests  8 passed (8)",
        "==> apps/web: npm run test\n Tests  3 passed (3)\nSKIP: lint",
    ] {
        report.summary = summary::read(raw.as_bytes()).unwrap();
        assert!(!report.valid(), "{raw}");
    }
    let good = b"==> apps/web: npm run test\n Tests  3 passed (3)\n";
    report.summary = summary::read(&good[..]).unwrap();
    assert!(report.valid());
    report.result = CheckResult::Unknown;
    assert!(report.valid());
    report.elapsed_ms = None;
    assert!(!report.valid());
    report.elapsed_ms = Some(1);
    report.result = CheckResult::Finished;
    report.summary = summary::read(std::io::Read::chain(
        &good[..],
        std::io::Read::take(std::io::repeat(0), 2 * 1024 * 1024),
    ))
    .unwrap();
    assert!(!report.valid());
    for state in [
        CheckResult::Changed,
        CheckResult::Incomplete,
        CheckResult::Unknown,
    ] {
        report.result = state;
        report.exit_code = Some(143);
        assert!(!report.valid());
    }
}
