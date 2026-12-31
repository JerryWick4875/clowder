use super::*;
use std::path::Path;

fn snapshot(dir: &Path) -> std::path::PathBuf {
    let source = dir.join("clowder.db");
    let (store, _) = Store::open_for_init(&source).unwrap();
    store.create_initial_account("alice", "unused", 0).unwrap();
    source
}

#[cfg(target_os = "linux")]
#[test]
fn upgrades_only_an_initialized_v11_copy_and_rechecks_it_before_recovery() {
    use crate::db::migration::publish;
    use std::{fs, os::unix::fs::PermissionsExt};

    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let source = fixture(dir.path());
    Connection::open(&source)
        .unwrap()
        .execute_batch("DROP TABLE development_requests; PRAGMA user_version = 11;")
        .unwrap();
    let original = fs::read(&source).unwrap();
    let out = dir.path().join("private");
    assert_eq!(
        crate::db::migrate_snapshot(&source, &out),
        std::process::ExitCode::FAILURE
    );
    assert!(!out.exists());
    assert!(matches!(
        Store::open_initialized(&source),
        Err(StoreError::UnsupportedSchema(11))
    ));
    publish(fs::File::open(&source).unwrap(), &out).unwrap();
    let copy = out.join("clowder.db");
    let store = Store::open_initialized(&copy).unwrap();
    let mut tasks = store.development_tasks();
    assert_eq!(tasks.by_request(1, "missing").unwrap(), None);
    let task = tasks
        .record(1, "start", &target(), Change::Start)
        .unwrap()
        .task;
    drop(store);
    let reopened = Store::open_initialized(&copy).unwrap();
    reopened.recover_on_startup(1).unwrap();
    assert_eq!(
        reopened
            .development_tasks()
            .current(1, &task.task_id)
            .unwrap(),
        Some(task)
    );
    drop(reopened);
    assert_eq!(fs::read(&source).unwrap(), original);
    let conn = Connection::open(&copy).unwrap();
    assert_eq!(
        conn.query_row("SELECT username FROM accounts WHERE id=1", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "alice"
    );
    conn.execute("DROP INDEX active_worktree", []).unwrap();
    assert!(matches!(
        Store::open_initialized(&copy),
        Err(StoreError::InvalidSchema)
    ));
    conn.execute(
        "CREATE INDEX active_worktree ON development_requests(task_id)",
        [],
    )
    .unwrap();
    assert!(matches!(
        Store::open_initialized(&copy),
        Err(StoreError::InvalidSchema)
    ));
    Connection::open(&source)
        .unwrap()
        .execute("CREATE TABLE unexpected(id)", [])
        .unwrap();
    let rejected = dir.path().join("rejected");
    assert!(publish(fs::File::open(&source).unwrap(), &rejected).is_err());
    assert!(!rejected.exists());
}

fn fixture(dir: &Path) -> std::path::PathBuf {
    let source = snapshot(dir);
    let conn = Connection::open(&source).unwrap();
    conn.execute_batch("
        INSERT INTO accounts(username,password_hash,created_at) VALUES('bob','unused',0);
        INSERT INTO environments VALUES('env','linux',0),('env2','linux',0);
        INSERT INTO environment_identities(environment_id,device_name,system_account,status,created_at)
            VALUES('env','linux','user','active',0),('env2','linux','user','active',0);
        INSERT INTO pairing_invitations(id,token_hash,created_by_account_id,created_at,expires_at,status,environment_id)
            VALUES('pair',X'01',1,0,1,'consumed','env'),('other',X'02',2,0,1,'consumed','env2');
        INSERT INTO chat_sessions(id,account_id,environment_id,instance_id,directory,canonical_directory,provider_id,model_id,variant,created_at,updated_at)
            VALUES('root',1,'env','tool','/work','/work','provider','model','',0,0),
                  ('peer',2,'env2','tool','/work','/work','provider','model','',0,0);
    ").unwrap();
    source
}

fn target() -> Target {
    Target {
        ticket: Ticket {
            host: "github.com".into(),
            repository_id: 7,
            number: 548,
            ticket_id: 42,
        },
        binding: Binding {
            session_id: "root".into(),
            environment_id: "env".into(),
            system_account: "user".into(),
            instance_id: "tool".into(),
            directory: "/work".into(),
            worktree: (1, 2),
            common_dir: (1, 3),
            git_dir: (1, 4),
            branch: "feat/task".into(),
            base: "base".into(),
            head: "head".into(),
            tree: "tree".into(),
            manifest: "digest".into(),
            generation: 4,
            authority_revision: 8,
        },
    }
}

#[test]
fn competing_connections_get_one_task_and_replay_the_original_request_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let barrier = std::sync::Barrier::new(2);
    let winner = std::thread::scope(|scope| {
        let results = ["one", "two"]
            .map(|id| {
                let barrier = &barrier;
                let store = Store::open_initialized(&path).unwrap();
                scope.spawn(move || {
                    barrier.wait();
                    store
                        .development_tasks()
                        .record(1, id, &target(), Change::Start)
                })
            })
            .map(|join| join.join().unwrap());
        assert_eq!(
            results
                .iter()
                .filter(|r| matches!(r, Err(StoreError::RequestConflict)))
                .count(),
            1
        );
        results.into_iter().find_map(Result::ok).unwrap().task
    });
    assert_eq!(
        (winner.phase, winner.next(), winner.revision),
        (Phase::Waiting, Some(Next::User), 1)
    );
    assert_eq!(winner.target, target());
    let store = Store::open_initialized(&path).unwrap();
    store.recover_on_startup(1).unwrap();
    let mut db = store.development_tasks();
    let replay = db
        .record(1, &winner.request_id, &target(), Change::Start)
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.task, winner);
    assert_eq!(
        db.current(1, &winner.task_id).unwrap(),
        Some(winner.clone())
    );
    assert_eq!(db.by_request(2, &winner.request_id).unwrap(), None);
    assert_eq!(db.current(2, &winner.task_id).unwrap(), None);
    let mut other = target();
    other.binding.worktree.1 += 1;
    other.binding.branch.push('x');
    assert!(matches!(
        db.record(1, "another-copy", &other, Change::Start),
        Err(StoreError::RequestConflict)
    ));
    other.binding.tree = "other".into();
    assert!(matches!(
        db.record(1, &winner.request_id, &other, Change::Start),
        Err(StoreError::IdempotencyConflict)
    ));
}

#[test]
fn restart_keeps_an_unsettled_operation_under_its_original_number_and_holds_the_slot() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let store = Store::open_initialized(&path).unwrap();
    let mut db = store.development_tasks();
    let start = db
        .record(1, "start", &target(), Change::Start)
        .unwrap()
        .task;
    let sent = db
        .record(1, "action", &target(), Change::Intent(&start))
        .unwrap()
        .task;
    assert_eq!(
        (sent.phase, sent.revision, sent.next()),
        (Phase::Sent, 2, Some(Next::Executor))
    );
    assert!(
        db.record(1, "again", &target(), Change::Intent(&sent))
            .is_err()
    );
    let peer = Store::open_initialized(&path).unwrap();
    assert_eq!(
        peer.development_tasks().current(1, &sent.task_id).unwrap(),
        Some(sent.clone())
    );
    assert_eq!(db.by_request(1, "action").unwrap(), Some(sent.clone()));
    drop(peer);
    drop(store);

    let store = Store::open_initialized(&path).unwrap();
    store.recover_on_startup(1).unwrap();
    let mut db = store.development_tasks();
    let replay = db
        .record(1, "action", &target(), Change::Intent(&start))
        .unwrap();
    assert!(replay.replayed);
    let unknown = replay.task;
    assert!(db.settle(1, &sent, Outcome::Succeeded).is_err());
    assert_eq!(
        (unknown.phase, unknown.revision, unknown.next()),
        (Phase::Unknown, 3, Some(Next::User))
    );
    for change in [
        Change::Start,
        Change::Intent(&unknown),
        Change::Retry(&unknown),
        Change::Terminate(&unknown),
    ] {
        assert!(matches!(
            db.record(1, "again", &target(), change),
            Err(StoreError::RequestConflict)
        ));
    }
    assert_eq!(db.by_request(1, "again").unwrap(), None);

    let mut peer = target();
    assert!(db.record(2, "action", &peer, Change::Start).is_err());
    peer.binding.session_id = "peer".into();
    peer.binding.environment_id = "env2".into();
    peer.binding.branch.push('x');
    assert!(db.record(2, "action", &peer, Change::Start).is_err());
    peer.binding.worktree.1 += 1;
    peer.binding.branch = target().binding.branch;
    assert!(db.record(2, "action", &peer, Change::Start).is_err());
    peer.binding.branch.push('x');
    let separate = db.record(2, "action", &peer, Change::Start).unwrap().task;
    assert_ne!(separate.task_id, start.task_id);
    assert_eq!(db.by_request(1, "action").unwrap(), Some(unknown.clone()));
    drop(store);
    let store = Store::open_initialized(&path).unwrap();
    store.recover_on_startup(2).unwrap();
    let db = store.development_tasks();
    assert_eq!(db.by_request(2, "action").unwrap(), Some(separate));
    assert_eq!(db.current(1, &start.task_id).unwrap(), Some(unknown));
}

#[test]
fn only_the_current_verified_receipt_advances_the_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let store = Store::open_initialized(&path).unwrap();
    let mut db = store.development_tasks();
    let t = target();
    let start = db.record(1, "new", &t, Change::Start).unwrap().task;
    let sent = db
        .record(1, "implement", &t, Change::Intent(&start))
        .unwrap()
        .task;
    assert!(
        db.record(1, "stale", &t, Change::Terminate(&start))
            .is_err()
    );
    assert!(db.settle(2, &sent, Outcome::Succeeded).is_err());
    for change in [
        |r: &mut DevelopmentTask| r.revision -= 1,
        |r: &mut DevelopmentTask| r.attempt_id.push('x'),
        |r: &mut DevelopmentTask| r.request_id.push('x'),
        |r: &mut DevelopmentTask| r.target.binding.tree.push('x'),
        |r: &mut DevelopmentTask| r.target.binding.generation += 1,
        |r: &mut DevelopmentTask| r.target.binding.authority_revision += 1,
    ] {
        let mut wrong = sent.clone();
        change(&mut wrong);
        assert!(matches!(
            db.settle(1, &wrong, Outcome::Succeeded),
            Err(StoreError::RequestConflict)
        ));
    }
    let done = db.settle(1, &sent, Outcome::Succeeded).unwrap();
    assert_eq!(
        (done.phase, done.revision, done.next()),
        (Phase::Confirmed, 3, Some(Next::Server))
    );
    let mut stale = t.clone();
    stale.binding.tree = "changed".into();
    assert!(
        db.record(1, "check", &stale, Change::Intent(&done))
            .is_err()
    );
    let check = db
        .record(1, "check", &t, Change::Intent(&done))
        .unwrap()
        .task;
    assert_eq!(check.step, Step::Check);
    assert!(db.settle(1, &sent, Outcome::Failed).is_err());
    let failed = db.settle(1, &check, Outcome::Failed).unwrap();
    assert_eq!(
        (failed.phase, failed.next()),
        (Phase::Waiting, Some(Next::User))
    );
    let end = db
        .record(1, "end", &t, Change::Terminate(&failed))
        .unwrap()
        .task;
    assert_eq!((end.phase, end.next()), (Phase::Terminated, None));
    assert_eq!(db.for_worktree(1, t.binding.worktree).unwrap(), None);
    assert!(db.record(1, "more", &t, Change::Intent(&end)).is_err());
    let retry = db.record(1, "retry", &t, Change::Retry(&end)).unwrap().task;
    assert_eq!(retry.task_id, start.task_id);
    assert_ne!(retry.attempt_id, start.attempt_id);
    assert_eq!((retry.revision, retry.step), (7, Step::Implement));
    assert!(db.settle(1, &check, Outcome::Succeeded).is_err());
    assert_eq!(db.by_request(1, "implement").unwrap(), Some(done));
    assert_eq!(db.current(1, &start.task_id).unwrap(), Some(retry.clone()));

    let pending = db
        .record(1, "new-action", &t, Change::Intent(&retry))
        .unwrap()
        .task;
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE environment_identities SET status='revoked' WHERE environment_id='env'",
            [],
        )
        .unwrap();
    assert!(db.settle(1, &pending, Outcome::Succeeded).is_err());
    let uncertain = db.settle(1, &pending, Outcome::Unknown).unwrap();
    assert_eq!(uncertain.phase, Phase::Unknown);
    assert_eq!(db.current(1, &retry.task_id).unwrap(), Some(uncertain));
}

#[test]
fn binding_requires_the_current_login_and_only_one_ticket_can_reserve_a_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let store = Store::open_initialized(&path).unwrap();
    let expired = store.create_login_session(1, &[1; 32], "a", 0, 1).unwrap();
    let login = store
        .create_login_session(1, &[2; 32], "b", 0, i64::MAX)
        .unwrap();
    let mut tasks = store.development_tasks();
    assert!(tasks.bind(1, expired, "old", &target()).is_err());
    let barrier = std::sync::Barrier::new(2);
    let winner = std::thread::scope(|scope| {
        let results = [41, 42]
            .map(|number| {
                let barrier = &barrier;
                let store = Store::open_initialized(&path).unwrap();
                scope.spawn(move || {
                    let mut t = target();
                    t.ticket.number = number;
                    t.ticket.ticket_id = 100 + number;
                    barrier.wait();
                    store
                        .development_tasks()
                        .bind(1, login, &format!("try-{number}"), &t)
                })
            })
            .map(|handle| handle.join().unwrap());
        assert_eq!(
            results
                .iter()
                .filter(|r| matches!(r, Err(StoreError::RequestConflict)))
                .count(),
            1
        );
        results.into_iter().find_map(Result::ok).unwrap().task
    });
    let number = winner.target.ticket.number;
    assert_eq!(tasks.for_worktree(2, (1, 2)).unwrap(), None);
    assert_eq!(tasks.for_worktree(1, (1, 5)).unwrap(), None);
    assert_eq!(tasks.for_worktree(1, (1, 2)).unwrap(), Some(winner.clone()));
    assert_eq!(tasks.for_ticket(1, 7, number).unwrap(), Some(winner));
    assert_eq!(tasks.for_ticket(2, 7, number).unwrap(), None);
    assert_eq!(tasks.for_ticket(1, 8, number).unwrap(), None);
    let mut replaced = target();
    replaced.binding.worktree.1 += 10;
    replaced.binding.branch.push('2');
    assert!(tasks.bind(1, login, "replaced", &replaced).is_err());
}

#[test]
fn claim_keeps_the_original_binding_and_fences_competing_or_partial_requests() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let store = Store::open_initialized(&path).unwrap();
    let login = store
        .create_login_session(1, &[1; 32], "login", 0, i64::MAX)
        .unwrap();
    let mut db = store.development_tasks();
    let original = db.bind(1, login, "bind", &target()).unwrap().task;
    let claim = Claim {
        bound_request: "bind".into(),
        request_id: "claim".into(),
        actor: "alice".into(),
        actor_id: 9,
        repo: "demo/client".into(),
        digest: "digest".into(),
        comment: "agent: one".into(),
    };
    let send =
        |db: &mut DevelopmentTasks<'_>, task, plan, effect| db.claim(1, login, task, plan, effect);
    use ClaimEffect::*;
    assert!(send(&mut db, &original, &claim, Comment).is_err());
    let first = send(&mut db, &original, &claim, Assign).unwrap().task;
    assert!(send(&mut db, &original, &claim, Assign).unwrap().replayed);
    let other = Claim {
        request_id: "peer".into(),
        ..claim.clone()
    };
    assert!(send(&mut db, &original, &other, Assign).is_err());
    let done = db.settle(1, &first, Outcome::Succeeded).unwrap();
    assert!(
        db.record(1, "implement", &target(), Change::Intent(&done))
            .is_err()
    );
    assert!(send(&mut db, &done, &other, AddProgress).is_err());
    let version = clowder_protocol::WorktreeVersion {
        head: "a".repeat(40),
        tree: "b".repeat(40),
        manifest: "c".repeat(64),
    };
    assert!(
        db.begin_check(1, login, "partial", &done, &version)
            .is_err()
    );
    let pending = send(&mut db, &done, &claim, AddProgress).unwrap().task;
    assert_eq!(pending.task_id, original.task_id);
    assert_eq!(pending.attempt_id, original.attempt_id);
    store.recover_on_startup(1).unwrap();
    let current = db.for_ticket(1, 7, 548).unwrap().unwrap();
    assert_eq!(current.phase, Phase::Unknown);
    assert!(send(&mut db, &current, &claim, RemoveReady).is_err());
    assert_eq!(db.by_request(1, "claim").unwrap(), Some(done));
    assert_eq!(current.claim, Some(claim));
}

#[test]
fn project_checks_preserve_the_original_binding_failure_and_uncertain_retry() {
    use clowder_protocol::{CheckReport, CheckResult, WorktreeVersion};
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let store = Store::open_initialized(&path).unwrap();
    let login = store
        .create_login_session(1, &[1; 32], "csrf", 0, i64::MAX)
        .unwrap();
    let mut tasks = store.development_tasks();
    let mut bound = tasks.bind(1, login, "bound", &target()).unwrap().task;
    let claim = Claim {
        bound_request: "bound".into(),
        request_id: "claim".into(),
        actor: "alice".into(),
        actor_id: 9,
        repo: "demo/client".into(),
        digest: "digest".into(),
        comment: "agent: one".into(),
    };
    use ClaimEffect::*;
    for effect in [Assign, AddProgress, RemoveReady, Comment] {
        let sent = tasks.claim(1, login, &bound, &claim, effect).unwrap().task;
        assert_eq!(tasks.overview_step(1, &sent).unwrap(), Step::Claim(effect));
        let outcome = if effect == Comment {
            Outcome::Commented(99)
        } else {
            Outcome::Succeeded
        };
        bound = tasks.settle(1, &sent, outcome).unwrap();
    }
    let version = WorktreeVersion {
        head: "a".repeat(40),
        tree: "b".repeat(40),
        manifest: "c".repeat(64),
    };
    let failed = CheckReport {
        result: CheckResult::Finished,
        started_ms: Some(7),
        ended_ms: Some(12),
        elapsed_ms: Some(5),
        exit_code: Some(1),
        summary: Default::default(),
    };
    assert!(
        tasks
            .begin_check(1, login + 1, "bad", &bound, &version)
            .is_err()
    );
    let first = tasks
        .begin_check(1, login, "first", &bound, &version)
        .unwrap();
    assert!(
        tasks
            .begin_check(1, login, "race", &bound, &version)
            .is_err()
    );
    assert_eq!(tasks.overview_step(1, &first).unwrap(), Step::Check);
    assert_eq!(first.next(), Some(Next::Executor));
    tasks
        .acquire_resource(1, login, &first, "first", None)
        .unwrap();
    tasks.finish_check(1, &first, Some(&failed)).unwrap();
    let current = tasks.current(1, &bound.task_id).unwrap().unwrap();
    assert_eq!(current.target.binding.base, "base");
    assert_eq!(current.target.binding.head, version.head);
    assert_eq!(current.phase, Phase::Confirmed);
    assert_eq!(
        tasks.overview_step(1, &current).unwrap(),
        Step::Claim(Comment)
    );
    assert_eq!(current.next(), Some(Next::User));
    assert_eq!(current.claim_receipt, bound.claim_receipt);
    assert_eq!(
        tasks
            .by_request(1, &claim.operation(Comment))
            .unwrap()
            .as_ref(),
        Some(&bound)
    );
    let proof = serde_json::json!({"result":"FAIL"});
    let save = |id, previous| tasks.save_proof(1, login, &current, id, previous, &proof);
    assert!(
        tasks
            .save_proof(1, login + 1, &current, "wrong", None, &proof)
            .is_err()
    );
    save("draft", None).unwrap();
    assert!(save("competing", None).is_err());
    assert_eq!(
        tasks.proof(1, &current).unwrap(),
        Some(("draft".into(), proof.clone()))
    );
    assert_eq!(tasks.proof(2, &current).unwrap(), None);
    let second = tasks
        .begin_check(1, login, "retry", &current, &version)
        .unwrap();
    tasks
        .acquire_resource(1, login, &second, "retry", None)
        .unwrap();
    assert!(save("late", Some("draft")).is_err());
    assert_eq!(tasks.proof(1, &second).unwrap(), None);
    assert!(tasks.finish_check(1, &first, None).is_err());
    drop(store);
    let store = Store::open_initialized(&path).unwrap();
    store.recover_on_startup(2).unwrap();
    let tasks = store.development_tasks();
    assert!(tasks.finish_check(1, &second, Some(&failed)).is_err());
    let current = tasks.current(1, &bound.task_id).unwrap().unwrap();
    assert!(
        tasks
            .begin_check(1, login, "again", &current, &version)
            .is_err()
    );
    assert_eq!(tasks.overview_step(1, &current).unwrap(), Step::Check);
    assert_eq!(current.next(), Some(Next::User));
    let history = tasks.checks(1, &current).unwrap();
    assert_eq!(history.len(), 2);
    tasks
        .confirm_resource_end(1, login, &current, ResourceReceipt::Check(&failed))
        .unwrap();
    assert_eq!(
        tasks.check_snapshot(1, &current).unwrap().1["latest"]["ended"],
        true
    );
    assert_eq!(history[0].report, Some(failed));
    assert_eq!(history[1].phase, Phase::Unknown);
    assert!(tasks.checks(2, &current).unwrap().is_empty());
    assert_eq!(tasks.bound_request(1, &current).unwrap(), "bound");
}

#[test]
fn reports_keep_the_claim_and_fence_duplicate_or_uncertain_writes_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let store = Store::open_initialized(&path).unwrap();
    let login = store
        .create_login_session(1, &[1; 32], "login", 0, i64::MAX)
        .unwrap();
    let mut db = store.development_tasks();
    let mut task = db.bind(1, login, "bind", &target()).unwrap().task;
    let claim = Claim {
        bound_request: "bind".into(),
        request_id: "claim".into(),
        actor: "alice".into(),
        actor_id: 9,
        repo: "demo/client".into(),
        digest: "digest".into(),
        comment: "agent: one".into(),
    };
    let issue = serde_json::json!({"title":"草稿丢失"});
    assert!(db.begin_report(1, login, &task, "first", &issue).is_err());
    use ClaimEffect::*;
    for effect in [Assign, AddProgress, RemoveReady, Comment] {
        let sent = db.claim(1, login, &task, &claim, effect).unwrap().task;
        task = db
            .settle(
                1,
                &sent,
                if effect == Comment {
                    Outcome::Commented(7)
                } else {
                    Outcome::Succeeded
                },
            )
            .unwrap();
    }
    assert!(
        db.begin_report(1, login + 1, &task, "first", &issue)
            .is_err()
    );
    let first = db.begin_report(1, login, &task, "first", &issue).unwrap();
    assert!(db.begin_report(1, login, &task, "first", &issue).is_err());
    assert!(db.begin_report(1, login, &task, "peer", &issue).is_err());
    drop(store);
    let store = Store::open_initialized(&path).unwrap();
    store.recover_on_startup(1).unwrap();
    let db = store.development_tasks();
    assert!(db.report(2, &task, None).unwrap().is_none());
    let prior = db.report(1, &task, None).unwrap().unwrap();
    assert_eq!(prior, first);
    let other = serde_json::json!({"title":"选票卡住"});
    assert!(db.begin_report(1, login, &task, "second", &other).is_err());
    db.confirm_report(1, login, &first, 73, 1073).unwrap();
    assert!(db.confirm_report(1, login, &prior, 74, 1074).is_err());
    assert!(db.begin_report(1, login, &task, "again", &issue).is_err());
    assert!(db.begin_report(1, login, &task, "first", &other).is_err());
    db.begin_report(1, login, &task, "second", &other).unwrap();
    assert_eq!(
        db.report(1, &task, Some("first")).unwrap().unwrap().created,
        Some((73, 1073))
    );
    assert_eq!(db.current(1, &task.task_id).unwrap(), Some(task));
}

#[test]
fn candidate_commit_requires_its_own_receipt_and_preserves_an_uncertain_revision() {
    use clowder_protocol::{CommitIntent, CommitPermit, CommitPlan, CommitReport, CommitResult};
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let store = Store::open_initialized(&path).unwrap();
    let login = store
        .create_login_session(1, &[1; 32], "csrf", 0, i64::MAX)
        .unwrap();
    let mut tasks = store.development_tasks();
    let mut origin = target();
    origin.binding.branch = "feat/548-demo".into();
    origin.binding.head = "1".repeat(40);
    origin.binding.base = origin.binding.head.clone();
    let bound = tasks.bind(1, login, "bound", &origin).unwrap().task;
    let mut intent = CommitIntent {
        task_id: bound.task_id.clone(),
        attempt_id: bound.attempt_id.clone(),
        revision: 2,
        authority: origin.binding.authority_revision,
        head: origin.binding.head.clone(),
        permit: CommitPermit {
            files: vec!["file".into()],
            pre_commit: "2".repeat(64),
            commit_msg: "3".repeat(64),
        },
        plan: CommitPlan {
            tree: "4".repeat(40),
            manifest: "5".repeat(64),
            index: "6".repeat(64),
            changes: vec!["M".into()],
        },
        message: "fix: 修复草稿".into(),
    };
    let sent = tasks
        .begin_commit(1, login, "one", &bound, &intent)
        .unwrap();
    assert_eq!(tasks.overview_step(1, &sent).unwrap(), Step::Commit);
    assert!(tasks.finish_check(1, &sent, None).is_err());
    let mut report = CommitReport {
        result: CommitResult::Committed,
        started_ms: 1,
        ended_ms: 2,
        exit_code: Some(0),
        head: Some("7".repeat(40)),
        parent: Some(origin.binding.base.clone()),
        tree: Some("8".repeat(40)),
    };
    assert!(tasks.finish_commit(1, &sent, Some(&report)).is_err());
    report.tree = Some(intent.plan.tree.clone());
    tasks.finish_commit(1, &sent, Some(&report)).unwrap();
    let done = tasks.current(1, &bound.task_id).unwrap().unwrap();
    assert_eq!(done.target.binding.head, "7".repeat(40));
    assert_eq!(done.target.binding.base, origin.binding.base);
    assert!(tasks.checks(1, &done).unwrap().is_empty());
    use clowder_protocol::{PushPermit, PushRemote, PushReport, PushResult};
    let permit = PushPermit {
        number: 548,
        remote: (2, 9),
        pre_push: "c".repeat(64),
    };
    let request = "push-first-00000001";
    assert!(tasks.push_intent(1, &bound, request, &permit).is_err());
    let push = tasks.push_intent(1, &done, request, &permit).unwrap();
    assert_eq!(push.expected, None);
    let dispatched = tasks.begin_push(1, login, &done, &push).unwrap();
    assert!(tasks.begin_push(1, login, &done, &push).is_err());
    assert_eq!(tasks.overview_step(1, &dispatched).unwrap(), Step::Push);
    tasks
        .acquire_resource(1, login, &dispatched, request, None)
        .unwrap();
    let mut published = PushReport {
        result: PushResult::Pushed,
        started_ms: 1,
        ended_ms: 2,
        hook_exit: None,
        git_exit: Some(0),
        remote: Some(PushRemote {
            head: report.head.clone(),
        }),
    };
    assert!(tasks.finish_push(1, &dispatched, Some(&published)).is_err());
    published.hook_exit = Some(0);
    let (pending, busy) = tasks.push_snapshot(1, &dispatched).unwrap();
    tasks.finish_push(1, &dispatched, Some(&published)).unwrap();
    let (settled, free) = tasks.push_snapshot(1, &dispatched).unwrap();
    assert!(pending[0].report.is_none());
    assert_eq!(busy["latest"]["ended"], false);
    assert_eq!(settled[0].report.as_ref(), Some(&published));
    assert_eq!(free["latest"]["ended"], true);
    let done = tasks.current(1, &bound.task_id).unwrap().unwrap();
    assert!(
        tasks
            .push_intent(1, &done, "second-push-000001", &permit)
            .is_err()
    );
    assert_eq!(tasks.pushes(1, &done).unwrap()[0].report, Some(published));
    intent.revision = done.revision + 1;
    intent.head = done.target.binding.head.clone();
    let next = tasks.begin_commit(1, login, "two", &done, &intent).unwrap();
    drop(store);
    let store = Store::open_initialized(&path).unwrap();
    store.recover_on_startup(5).unwrap();
    let tasks = store.development_tasks();
    assert!(tasks.finish_commit(1, &next, Some(&report)).is_err());
    let history = tasks.commits(1, &done).unwrap();
    assert_eq!(history[0].report, Some(report));
    assert_eq!(history[1].phase, "Unknown");
    assert!(
        tasks
            .begin_commit(1, login, "retry", &done, &intent)
            .is_err()
    );
}

#[test]
fn development_authorization_reserves_only_a_fresh_root_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let store = Store::open_initialized(&path).unwrap();
    let login = store
        .create_login_session(1, &[1; 32], "alice", 0, i64::MAX)
        .unwrap();
    let mut tasks = store.development_tasks();
    let approval = DevelopmentAuthorization {
        login,
        scope: clowder_protocol::DevelopmentScope {
            codex_version: "0.179.0".into(),
            files: vec!["src/main.rs".into()],
        },
        digest: "ticket".into(),
        confirmation_hash: "once".into(),
    };
    let mut t = target();
    assert!(tasks.authorize(1, "old", &t, &approval).is_err());
    t.binding.session_id = format!("dev_{}", "a".repeat(32));
    assert!(tasks.authorize(1, "used-instance", &t, &approval).is_err());
    t.binding.instance_id = "codex-development".into();
    let saved = tasks.authorize(1, "first", &t, &approval).unwrap();
    assert_eq!(saved.task.authorization.as_ref(), Some(&approval));
    assert_eq!(
        tasks.by_request(1, "first").unwrap(),
        Some(saved.task.clone())
    );
    assert!(tasks.authorize(1, "first", &t, &approval).unwrap().replayed);
    assert!(tasks.authorize(1, "duplicate", &t, &approval).is_err());
    assert!(
        tasks
            .record(1, "dispatch", &t, Change::Intent(&saved.task))
            .is_err()
    );
    assert!(
        store
            .find_chat_session_for_account(&t.binding.session_id, 1)
            .unwrap()
            .is_none()
    );
    t.binding.session_id = format!("dev_{}", "b".repeat(32));
    t.ticket.number += 1;
    assert!(tasks.authorize(1, "other", &t, &approval).is_err());
    let peer = store
        .create_login_session(1, &[2; 32], "alice", 0, i64::MAX)
        .unwrap();
    tasks
        .require_authorization_review(1, peer, &saved.task)
        .unwrap();
    assert_eq!(
        tasks.for_worktree(1, (1, 2)).unwrap(),
        Some(saved.task.clone())
    );

    tasks
        .require_authorization_review(1, login, &saved.task)
        .unwrap();
    tasks
        .require_authorization_review(1, login, &saved.task)
        .unwrap();
    drop(store);
    let store = Store::open_initialized(&path).unwrap();
    let mut tasks = store.development_tasks();
    let mut expected = saved.task;
    expected.phase = Phase::Unknown;
    expected.revision += 1;
    assert_eq!(
        tasks.for_worktree(1, (1, 2)).unwrap(),
        Some(expected.clone())
    );
    assert!(tasks.authorize(1, "other", &t, &approval).is_err());
    let replay = tasks
        .authorize(1, "first", &expected.target, &approval)
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.task, expected);
    assert_eq!(
        Connection::open(path)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM chat_sessions WHERE id GLOB 'dev_*'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
}

fn claim_for_draft(
    db: &mut DevelopmentTasks,
    login: i64,
    mut task: DevelopmentTask,
) -> (DevelopmentTask, Claim) {
    let claim = Claim {
        bound_request: "bind".into(),
        request_id: "claim".into(),
        actor: "alice".into(),
        actor_id: 9,
        repo: "demo/client".into(),
        digest: "digest".into(),
        comment: "agent: one".into(),
    };
    use ClaimEffect::*;
    for effect in [Assign, AddProgress, RemoveReady, Comment] {
        let sent = db.claim(1, login, &task, &claim, effect).unwrap().task;
        let outcome = if effect == Comment {
            Outcome::Commented(7)
        } else {
            Outcome::Succeeded
        };
        task = db.settle(1, &sent, outcome).unwrap();
    }
    (task, claim)
}

#[test]
fn proof_publication_reserves_one_revision_until_readback() {
    exercise_review(false, false);
}

#[test]
fn interrupted_review_releases_the_device_without_authorizing_a_verdict() {
    exercise_review(true, false);
}

#[test]
fn review_after_release_recovers_original_answer_without_touching_next_holder() {
    exercise_review(false, true);
}

#[test]
fn review_after_release_recovers_original_interruption_without_touching_next_holder() {
    exercise_review(true, true);
}

fn exercise_review(interrupted: bool, released: bool) {
    use clowder_protocol::{CheckReport, CheckResult, WorktreeVersion};
    use serde_json::{Value, json};
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let store = Store::open_initialized(&path).unwrap();
    let login = store
        .create_login_session(1, &[1; 32], "csrf", 0, i64::MAX)
        .unwrap();
    let mut db = store.development_tasks();
    db.connection().execute_batch("
        UPDATE chat_sessions SET id='implementation_001',provider_id='offline',model_id='gpt-5.4',variant='default' WHERE id='root';
        INSERT INTO environments VALUES('review','linux',0);
        INSERT INTO environment_identities(environment_id,device_name,system_account,status,created_at)
            VALUES('review','linux','user','active',0);
        INSERT INTO pairing_invitations(id,token_hash,created_by_account_id,created_at,expires_at,status,environment_id)
            VALUES('review',X'07',1,0,1,'consumed','review');
    ").unwrap();
    let mut source = target();
    source.binding.session_id = "implementation_001".into();
    let task = db.bind(1, login, "bind", &source).unwrap().task;
    let (task, _) = claim_for_draft(&mut db, login, task);
    let intent = json!({"operation":"draft"});
    let pending = db.begin_draft(1, login, &task, "draft", &intent).unwrap();
    db.confirm_draft(1, login, &pending, &json!({"number":73}))
        .unwrap();
    let current = || db.current(1, &task.task_id).unwrap().unwrap();
    let version = WorktreeVersion {
        head: "a".repeat(40),
        tree: "b".repeat(40),
        manifest: "c".repeat(64),
    };
    let check = db
        .begin_check(1, login, "check", &current(), &version)
        .unwrap();
    let state = || db.oversight_state(1, source.ticket.repository_id).unwrap();
    let queued = state();
    db.acquire_resource(1, login, &current(), "check", None)
        .unwrap();
    assert_ne!(queued, state());
    assert!(!queued.is_empty());
    db.finish_check(
        1,
        &check,
        Some(&CheckReport {
            result: CheckResult::Finished,
            started_ms: Some(7),
            ended_ms: Some(12),
            elapsed_ms: Some(5),
            exit_code: Some(0),
            summary: clowder_protocol::CheckSummary {
                suites: vec![clowder_protocol::Suite {
                    unit: "apps/web".into(),
                    passed: 1,
                    ..Default::default()
                }],
                ..Default::default()
            },
        }),
    )
    .unwrap();
    let current = current();
    let save = |id, previous, proof| db.save_proof(1, login, &current, id, previous, &proof);
    save("old", None, json!({"complete":true})).unwrap();
    let proof = json!({"complete":true,"summary":"corrected"});
    save("saved", Some("old"), proof.clone()).unwrap();
    let send = |user, id, saved| {
        db.begin_publication(1,user,&current,&json!({"operation":id,"check_request":"check","proof_request":saved,"draft_request":"draft"}))
    };
    assert!(send(login, "stale", "old").is_err());
    assert!(send(login + 1, "wrong", "saved").is_err());
    let pending = send(login, "first", "saved").unwrap();
    assert_eq!(
        db.pending_effects(1, &current).unwrap(),
        [json!({"step":"publication","request":"first"})]
    );
    assert!(db.pending_effects(2, &current).unwrap().is_empty());
    assert!(send(login, "race", "saved").is_err());
    assert!(save("other", Some("saved"), proof.clone()).is_err());
    assert!(
        db.begin_check(1, login, "check2", &current, &version)
            .is_err()
    );
    assert!(db.publication(2, &current, None).unwrap().is_none());
    assert_eq!(
        db.publication(1, &current, Some("first")).unwrap().unwrap(),
        pending
    );
    let receipt = |id: i64| {
        json!({
            "url": format!("https://github.com/demo/client/pull/73#issuecomment-{id}"),
            "attachments": []
        })
    };
    let mut reconnected = current.clone();
    reconnected.target.binding.generation += 1;
    assert!(
        db.confirm_publication(1, login, &reconnected, &pending, &receipt(123))
            .is_err()
    );
    db.confirm_publication(1, login, &current, &pending, &receipt(123))
        .unwrap();
    // Two readers can both have fetched the same pending record before either verifies it.
    db.confirm_publication(1, login, &current, &pending, &receipt(123))
        .unwrap();
    assert!(
        db.confirm_publication(1, login, &current, &pending, &receipt(124))
            .is_err()
    );
    assert!(send(login, "retry", "saved").is_err());
    let probe = clowder_protocol::ReviewProbe {
        target: clowder_protocol::ReviewTarget {
            environment_id: "review".into(),
            system_account: "user".into(),
            instance_id: "codex".into(),
        },
        generation: 3,
        repo: "demo/client".into(),
        repo_id: 7,
        branch: source.binding.branch.clone(),
        version: version.clone(),
    };
    let request = clowder_protocol::ReviewRequest {
        request_id: "probe_0000000001".into(),
        job: probe.delegate(
            &source.binding.session_id,
            "dlg_000000000001",
            "creq_000000000001",
            "ses_000000000001",
            "AC01".into(),
        ),
        probe,
    };
    let review = |id| db.begin_review(1, login, &current, id, "first", &request);
    assert!(
        db.begin_review(1, login, &current, "early", "wrong", &request)
            .is_err()
    );
    let mut wrong = request.clone();
    wrong.probe.target.environment_id = "env2".into();
    assert!(
        db.review(1, login, &current, &wrong.probe.target, None)
            .is_err()
    );
    if released {
        // A review holds a side record. Withdrawing it must unblock the same candidate.
        review("withdrawn").unwrap();
        let target = &request.probe.target;
        let cancel = |check| {
            db.cancel_resource(
                1,
                login,
                &current,
                "withdrawn",
                CancelTarget::Review(target, check),
            )
        };
        assert!(cancel("other-check").is_err());
        assert_eq!(cancel("check").unwrap(), "cancelled");
        assert!(
            db.acquire_resource(1, login, &current, "withdrawn", Some(target))
                .is_err()
        );
        assert!(
            db.review(1, login, &current, target, None)
                .unwrap()
                .is_none()
        );
        let (saved, resource) = db
            .review_snapshot(1, login, &current, target, Some("withdrawn"))
            .unwrap();
        assert_eq!(saved.unwrap()["outcome"], "cancelled");
        assert_eq!(resource["latest"]["cancelled"], true);
    }
    review("review").unwrap();
    db.acquire_resource(1, login, &current, "review", Some(&request.probe.target))
        .unwrap();
    assert!(review("concurrent").is_err());
    assert!(save("blocked", Some("saved"), proof.clone()).is_err());
    assert!(
        db.finish_review(1, login, &current, "review", &wrong, "reply")
            .is_err()
    );
    let mut newer = request.clone();
    newer.probe.generation += 1;
    assert!(
        db.finish_review(1, login, &current, "review", &newer, "late PASS")
            .is_err()
    );
    let lookup = || {
        db.review(1, login, &current, &request.probe.target, None)
            .unwrap()
            .unwrap()
    };
    assert_eq!(lookup()["operation"], "review");
    assert_eq!(lookup()["check"], "check");
    assert!(
        db.review(1, login, &current, &request.probe.target, Some("wrong"))
            .unwrap()
            .is_none()
    );
    assert!(lookup()["answer"].is_null());
    let verdict = |id: &str| {
        json!({"operation":id, "review":"review","check_request":"check",
        "proof_request":"saved","publication":"first","round":1,"passed":true,"open":[],"draft_request":"draft"})
    };
    let reserve =
        |id: &str| db.reserve_review_write(1, login, &current, &request.probe.target, &verdict(id));
    assert!(reserve("early").is_err());
    if released {
        let peer = store
            .create_login_session(1, &[2; 32], "peer", 0, i64::MAX)
            .unwrap();
        db.review_stopped(1, "review", false).unwrap();
        db.confirm_review_end(1, peer, &current, "review", &request, false)
            .unwrap();
        assert_eq!(lookup()["outcome"], "ended");
        assert!(lookup()["answer"].is_null());
        let resource = || {
            db.connection().query_row(
            "SELECT snapshot->>'$.resource' FROM development_requests WHERE request_id='review'",
            [], |r| r.get::<_, String>(0)).unwrap()
        };
        let released_slot = resource();
        // Another task already owns the device when the original login returns.
        db.connection().execute(
            "INSERT INTO development_requests (account_id,request_id,fingerprint,current,snapshot)
              SELECT account_id,'other',X'01',0,json_set(snapshot,'$.task_id','other','$.phase','Sent',
                '$.resource',json_object('kind','other','queued',1,'started',2))
              FROM development_requests WHERE account_id=1 AND current", []).unwrap();
        assert!(
            db.finish_review(1, peer, &current, "review", &request, "forged")
                .is_err()
        );
        assert!(
            db.confirm_review_end(1, peer, &current, "review", &request, true)
                .is_err()
        );
        assert!(
            db.finish_review(1, login, &current, "review", &newer, "late PASS")
                .is_err()
        );
        if interrupted {
            db.confirm_review_end(1, login, &current, "review", &request, true)
                .unwrap();
            assert_eq!(lookup()["outcome"], "interrupted");
            assert!(lookup()["answer"].is_null());
        } else {
            db.finish_review(1, login, &current, "review", &request, "original")
                .unwrap();
            assert_eq!(lookup()["answer"], "original");
        }
        assert_eq!(resource(), released_slot);
        let (_, status) = db
            .review_snapshot(1, login, &current, &request.probe.target, None)
            .unwrap();
        assert_eq!(status["holder"]["kind"], "other");
        assert_eq!(status["latest"]["ended"], true);
        assert!(
            db.finish_review(1, login, &current, "review", &request, "overwrite")
                .is_err()
        );
        return;
    }
    if interrupted {
        let end = |original| db.confirm_review_end(1, login, &current, "review", original, true);
        assert!(end(&request).is_err());
        db.review_stopped(1, "review", false).unwrap();
        assert!(end(&newer).is_err());
        end(&request).unwrap();
        assert_eq!(lookup()["outcome"], "interrupted");
        assert!(lookup()["answer"].is_null());
        assert!(reserve("cannot_pass").is_err());
        assert!(review("cannot_repeat").is_err());
        assert!(
            db.finish_review(1, login, &current, "review", &request, "late PASS")
                .is_err()
        );
        let (_, status) = db
            .review_snapshot(1, login, &current, &request.probe.target, None)
            .unwrap();
        assert_eq!(status["latest"]["ended"], true);
        assert!(status["holder"].is_null());
        return;
    }
    db.finish_review(1, login, &current, "review", &request, "reply")
        .unwrap();
    assert_eq!(lookup()["answer"], "reply");
    assert!(review("repeat").is_err());
    assert_eq!(lookup()["round"], 1);
    for field in [
        "review",
        "check_request",
        "proof_request",
        "publication",
        "round",
    ] {
        let mut mismatch = verdict("mismatch");
        mismatch[field] = json!("other");
        assert!(
            db.reserve_review_write(1, login, &current, &request.probe.target, &mismatch)
                .is_err(),
            "{field}"
        );
    }
    assert!(
        db.reserve_review_write(
            1,
            login + 1,
            &current,
            &request.probe.target,
            &verdict("bad")
        )
        .is_err()
    );
    assert!(db.pending_effects(1, &current).unwrap().is_empty());
    reserve("once").unwrap();
    assert_eq!(
        db.pending_effects(1, &current).unwrap(),
        [json!({"step":"verdict","request":"once"})]
    );
    assert!(reserve("race").is_err());
    assert!(save("during", Some("saved"), proof.clone()).is_err());
    assert!(db.verdict_history(1, &current).unwrap().is_empty());
    let confirm =
        |id: &str| db.confirm_review_write(1, login, &current, &request.probe.target, &verdict(id));
    assert!(confirm("race").is_err());
    let ready = |id: &str| json!({"operation":id,"verdict":verdict("once"),"ci":{"run":1}});
    let promote = |command: &Value| {
        db.reserve_review_write(1, login, &current, &request.probe.target, command)
    };
    assert!(promote(&ready("early")).is_err());
    assert!(
        db.delivery_record(1, login, &current, &request.probe.target, "review")
            .is_err()
    );
    confirm("once").unwrap();
    confirm("once").unwrap();
    let delivery = |id: &str| {
        json!({"operation":id,"verdict":verdict("once"),
        "message":{"review":"review","selected":[1]}})
    };
    let message = delivery("send");
    let delivery_record = || {
        db.delivery_record(1, login, &current, &request.probe.target, "review")
            .unwrap()
            .unwrap()
    };
    let mut other = message.clone();
    other["message"]["review"] = json!("another");
    assert!(promote(&other).is_err());
    promote(&message).unwrap();
    assert_eq!(delivery_record(), (message.clone(), false));
    assert!(promote(&delivery("competing")).is_err());
    assert!(save("during_delivery", Some("saved"), proof.clone()).is_err());
    let finish =
        |value: &Value| db.confirm_review_write(1, login, &current, &request.probe.target, value);
    let mut wrong = message.clone();
    wrong["message"]["selected"] = json!([2]);
    assert!(finish(&wrong).is_err());
    finish(&message).unwrap();
    assert_eq!(delivery_record(), (message.clone(), true));
    assert!(promote(&delivery("again")).is_err());
    let mut changed = ready("changed");
    changed["verdict"]["proof_request"] = json!("old");
    assert!(promote(&changed).is_err());
    let mut revised = current.clone();
    revised.target.binding.head = "d".repeat(40);
    assert!(db.verdict(1, &revised).unwrap().is_none());
    assert_eq!(db.verdict_history(1, &revised).unwrap(), [verdict("once")]);
    revised.attempt_id = "another".into();
    assert!(db.verdict_history(1, &revised).unwrap().is_empty());
    promote(&ready("ready")).unwrap();
    let recorded = db.ready(1, &current).unwrap().unwrap();
    assert_eq!(recorded, ready("ready"));
    let verify_history =
        || db.check_ready_verdict(1, login, &current, &request.probe.target, &recorded);
    assert!(verify_history().is_err());
    assert!(promote(&ready("peer")).is_err());
    assert!(save("during_ready", Some("saved"), proof.clone()).is_err());
    let settle = |command: &Value| {
        db.confirm_review_write(1, login, &current, &request.probe.target, command)
    };
    let mut changed = ready("ready");
    changed["ci"]["run"] = json!(2);
    assert!(settle(&changed).is_err());
    settle(&ready("ready")).unwrap();
    settle(&ready("ready")).unwrap();
    verify_history().unwrap();
    assert!(promote(&ready("duplicate")).is_err());
    assert!(reserve("replay").is_err());
    save("copy", Some("saved"), proof).unwrap();
    assert_eq!(delivery_record(), (message, true));
    assert!(verify_history().is_err());
    assert!(confirm("once").is_err());
    assert!(
        db.finish_review(1, login, &current, "review", &request, "late PASS")
            .is_err()
    );
    assert_eq!(lookup()["answer"], "reply");
    assert!(send(login, "same", "copy").is_err());
    assert!(review("after_save").is_err());
    save(
        "amended",
        Some("copy"),
        json!({"complete":true,"summary":"edited"}),
    )
    .unwrap();
    let updated = send(login, "updated", "amended").unwrap();
    let settle = |id| db.confirm_publication(1, login, &current, &updated, &receipt(id));
    assert!(settle(123).is_err());
    assert_eq!(
        db.publication(1, &current, None).unwrap().as_ref(),
        Some(&updated)
    );
    assert!(send(login, "replacement", "amended").is_err());
    settle(124).unwrap();
    settle(124).unwrap();
    assert_eq!(
        db.publication(1, &current, None).unwrap().unwrap().receipt,
        Some(receipt(124))
    );
    // Simulate receipts already stored by a version that allowed comment reuse.
    db.connection()
        .execute(
            "UPDATE development_requests SET snapshot=json_set(snapshot,'$.receipt',json(?))
         WHERE account_id=1 AND request_id='updated'",
            [receipt(123).to_string()],
        )
        .unwrap();
    assert!(db.publication(1, &current, None).is_err());
    assert_eq!(
        db.publication(1, &current, Some("first"))
            .unwrap()
            .unwrap()
            .receipt,
        Some(receipt(123))
    );
}

#[test]
fn handoff_pauses_the_claim_once_and_preserves_the_original_reservation() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let store = Store::open_initialized(&path).unwrap();
    let login = store
        .create_login_session(1, &[1; 32], "csrf", 0, i64::MAX)
        .unwrap();
    let mut db = store.development_tasks();
    let bound = db.bind(1, login, "bind", &target()).unwrap().task;
    let (task, claim) = claim_for_draft(&mut db, login, bound);
    let command = json!({"operation":"pause"});
    assert!(db.can_preview_handoff(1, &task).unwrap());
    let report = db
        .begin_report(1, login, &task, "follow-up", &json!({"title":"other"}))
        .unwrap();
    assert!(!db.can_preview_handoff(1, &task).unwrap());
    assert!(db.begin_handoff(1, login, &task, &command).is_err());
    assert_eq!(db.current(1, &task.task_id).unwrap(), Some(task.clone()));
    assert!(db.handoff(1, &task).unwrap().is_none());
    drop(store);
    let store = Store::open_initialized(&path).unwrap();
    store.recover_on_startup(3).unwrap();
    let db = store.development_tasks();
    let prior = db.report(1, &task, Some("follow-up")).unwrap().unwrap();
    assert_eq!(prior, report);
    assert!(!db.can_preview_handoff(1, &task).unwrap());
    assert!(db.begin_handoff(1, login, &task, &command).is_err());
    db.confirm_report(1, login, &prior, 98, 838).unwrap();
    assert!(db.can_preview_handoff(1, &task).unwrap());
    let pending = db.begin_handoff(1, login, &task, &command).unwrap();
    assert_eq!(pending.phase, Phase::Unknown);
    assert!(
        db.begin_handoff(1, login, &task, &json!({"operation":"peer"}))
            .is_err()
    );
    drop(store);
    let store = Store::open_initialized(&path).unwrap();
    store.recover_on_startup(3).unwrap();
    let db = store.development_tasks();
    assert_eq!(db.handoff(1, &task).unwrap().unwrap().intent, command);
    assert!(!db.current(1, &task.task_id).unwrap().unwrap().check_ready());
    assert!(db.confirm_draft(1, login, &pending, &json!(42)).is_err());
    db.confirm_handoff(1, login, &pending, 42).unwrap();
    let current = db
        .for_worktree(1, task.target.binding.worktree)
        .unwrap()
        .unwrap();
    assert_eq!(current.claim, Some(claim));
    assert_eq!(current.target, task.target);
    assert_eq!(current.phase, Phase::Confirmed);
    assert_eq!(db.handoff(1, &task).unwrap().unwrap().report, Some(42));
    assert!(!current.check_ready());
    assert!(
        db.begin_draft(1, login, &current, "draft", &json!({"operation":"draft"}))
            .is_err()
    );
}

#[test]
fn draft_pr_keeps_the_claim_and_prevents_recreation_even_after_recovery() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let store = Store::open_initialized(&path).unwrap();
    let login = store
        .create_login_session(1, &[1; 32], "csrf", 0, i64::MAX)
        .unwrap();
    let mut db = store.development_tasks();
    let task = db.bind(1, login, "bind", &target()).unwrap().task;
    let intent = json!({"operation":"draft"});
    assert!(db.begin_draft(1, login, &task, "draft", &intent).is_err());
    let (task, claim) = claim_for_draft(&mut db, login, task);
    assert!(
        db.begin_draft(1, login + 1, &task, "draft", &intent)
            .is_err()
    );
    assert!(db.begin_draft(1, login, &task, "peer", &intent).is_err());
    let pending = db.begin_draft(1, login, &task, "draft", &intent).unwrap();
    assert_eq!(pending.phase, Phase::Unknown);
    assert_eq!(db.overview_step(1, &pending).unwrap(), Step::Deliver);
    assert!(
        db.begin_draft(1, login, &task, "peer", &json!({"operation":"peer"}))
            .is_err()
    );
    drop(store);
    let store = Store::open_initialized(&path).unwrap();
    store.recover_on_startup(3).unwrap();
    let db = store.development_tasks();
    assert!(db.draft(2, &task).unwrap().is_none());
    assert_eq!(db.draft(1, &task).unwrap().unwrap().intent, intent);
    let created = json!({"number":73,"id":573,"url":"https://github.com/demo/client/pull/73"});
    assert!(db.confirm_draft(1, login + 1, &pending, &created).is_err());
    db.confirm_draft(1, login, &pending, &created).unwrap();
    assert!(db.confirm_draft(1, login, &pending, &created).is_err());
    let current = db.current(1, &task.task_id).unwrap().unwrap();
    assert_eq!(current.phase, Phase::Confirmed);
    assert_eq!(current.claim, Some(claim));
    assert_eq!(
        db.draft(1, &current).unwrap().unwrap().report,
        Some(created)
    );
    assert!(
        db.begin_draft(1, login, &current, "retry", &json!({"operation":"retry"}))
            .is_err()
    );
}

fn pending_patch(path: &Path) -> (Store, i64, DevelopmentTask, clowder_protocol::FilePatch) {
    use clowder_protocol::{FilePatch, PatchProgress};
    let store = Store::open_initialized(path).unwrap();
    let login = store
        .create_login_session(1, &[1; 32], "alice", 0, i64::MAX)
        .unwrap();
    let mut tasks = store.development_tasks();
    let scope = clowder_protocol::DevelopmentScope {
        codex_version: "0.179.0".into(),
        files: vec!["src/main.rs".into()],
    };
    let approval = DevelopmentAuthorization {
        login,
        scope,
        digest: "ticket".into(),
        confirmation_hash: "once".into(),
    };
    let mut t = target();
    t.binding.session_id = format!("dev_{}", "a".repeat(32));
    t.binding.instance_id = "codex-development".into();
    let start = tasks.authorize(1, "first", &t, &approval).unwrap().task;
    let item = FilePatch {
        item: "a".repeat(32),
        path: "src/main.rs".into(),
        diff: "@@ -1 +1 @@\n-old\n+new\n".into(),
        before: "b".repeat(64),
        after: "c".repeat(64),
    };
    let sent = tasks.begin_patch(1, login, &start, None).unwrap();
    assert!(tasks.begin_patch(1, login, &start, None).is_err());
    let pending = tasks
        .finish_patch(
            1,
            &sent,
            Some(PatchProgress {
                pending: Some(item.clone()),
                receipt: None,
                test_exit: None,
            }),
        )
        .unwrap();
    (store, login, pending, item)
}

#[test]
fn invalidated_login_cannot_answer_and_a_restart_expires_the_pending_item() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let (store, login, pending, patch) = pending_patch(&path);
    let id = format!("permission:{}", patch.item);
    let session = &pending.target.binding.session_id;
    let answer = clowder_protocol::PatchAnswer {
        patch,
        decision: clowder_protocol::InteractionDecision::Once,
    };
    store.revoke_login_session(login).unwrap();
    assert!(
        store
            .development_tasks()
            .begin_patch(1, login, &pending, Some(&answer))
            .is_err()
    );
    assert!(
        store
            .find_chat_session_for_account(session, 1)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .sync_cursors_for_environment("env")
            .unwrap()
            .iter()
            .all(|r| r.session_id != *session)
    );
    store.recover_on_startup(20).unwrap();
    assert_eq!(
        store
            .find_chat_interaction_for_account(session, &id, 1)
            .unwrap()
            .unwrap()
            .state,
        "expired"
    );
    assert_eq!(
        store
            .development_tasks()
            .by_request(1, "first")
            .unwrap()
            .unwrap()
            .phase,
        Phase::Unknown
    );
}

#[test]
fn patch_claim_is_single_use_and_late_completion_after_restart_is_unknown() {
    use clowder_protocol::{InteractionDecision, PatchAnswer, PatchProgress, PatchReceipt};
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let (store, login, pending, item) = pending_patch(&path);
    let tasks = store.development_tasks();
    let mut answer = PatchAnswer {
        patch: item,
        decision: InteractionDecision::Once,
    };
    assert!(
        tasks
            .begin_patch(1, login + 1, &pending, Some(&answer))
            .is_err()
    );
    answer.patch.path = "src/other.rs".into();
    assert!(
        tasks
            .begin_patch(1, login, &pending, Some(&answer))
            .is_err()
    );
    answer.patch.path = "src/main.rs".into();
    let claimed = tasks
        .begin_patch(1, login, &pending, Some(&answer))
        .unwrap();
    assert!(
        tasks
            .begin_patch(1, login, &pending, Some(&answer))
            .is_err()
    );
    let mut again = answer.patch.clone();
    again.item = "d".repeat(32);
    again.before = answer.patch.after.clone();
    again.after = "e".repeat(64);
    let receipt = PatchReceipt {
        native_status: "completed".into(),
        answer: answer.clone(),
        started: 1,
        ended: 2,
        readback: answer.patch.after.clone(),
    };
    let second = tasks
        .finish_patch(
            1,
            &claimed,
            Some(PatchProgress {
                receipt: Some(receipt.clone()),
                pending: Some(again.clone()),
                test_exit: None,
            }),
        )
        .unwrap();
    assert_eq!(second.patches.as_ref().unwrap().receipts, vec![receipt]);
    assert!(tasks.begin_patch(1, login, &second, Some(&answer)).is_err());
    answer.patch = again;
    answer.decision = InteractionDecision::Reject;
    let sent = tasks.begin_patch(1, login, &second, Some(&answer)).unwrap();
    drop(store);
    let store = Store::open_initialized(&path).unwrap();
    let tasks = store.development_tasks();
    assert_eq!(
        store.recover_on_startup(20).unwrap().converged_interactions,
        1
    );
    assert!(tasks.finish_patch(1, &sent, None).is_err());
    let task = tasks.by_request(1, "first").unwrap().unwrap();
    assert_eq!(task.phase, Phase::Unknown);
    assert!(tasks.begin_patch(1, login, &task, Some(&answer)).is_err());
}

#[test]
fn task_worktree_reservation_survives_restart_and_only_binds_verified_inodes() {
    use clowder_protocol::WorktreeResult;
    let dir = tempfile::tempdir().unwrap();
    let db = fixture(dir.path());
    let store = Store::open_initialized(&db).unwrap();
    let login = store
        .create_login_session(1, &[1; 32], "alice", 0, i64::MAX)
        .unwrap();
    let creation = Creation {
        batch: None,
        login,
        registration: "same".into(),
        digest: "ticket".into(),
        confirmation_hash: "once".into(),
        result: None,
    };
    let mut t = target();
    t.binding.session_id = format!("dev_{}", "1".repeat(32));
    t.binding.instance_id = "isolated".into();
    t.binding.worktree = (0, 42);
    t.binding.git_dir = (0, 42);
    let mut tasks = store.development_tasks();
    let sent = tasks
        .begin_creation(1, "operation", &t, &creation)
        .unwrap()
        .task;
    assert_eq!(sent.phase, Phase::Sent);
    assert!(
        tasks
            .begin_creation(1, "operation", &t, &creation)
            .unwrap()
            .replayed
    );
    assert!(tasks.begin_creation(1, "again", &t, &creation).is_err());
    assert!(
        store
            .find_chat_session_for_account(&t.binding.session_id, 1)
            .unwrap()
            .is_none()
    );
    drop(store);
    let store = Store::open_initialized(&db).unwrap();
    store.recover_on_startup(1).unwrap();
    let tasks = store.development_tasks();
    let unknown = tasks.by_request(1, "operation").unwrap().unwrap();
    assert_eq!(unknown.phase, Phase::Unknown);
    let result = Some(WorktreeResult::Created {
        worktree: (1, 50),
        git_dir: (1, 51),
    });
    assert!(tasks.finish_creation(1, login, &sent, result).is_err());
    assert!(
        tasks
            .finish_creation(1, login + 1, &unknown, result)
            .is_err()
    );
    let bound = tasks.finish_creation(1, login, &unknown, result).unwrap();
    assert_eq!(bound.phase, Phase::Waiting);
    assert_eq!(tasks.for_worktree(1, (1, 50)).unwrap(), Some(bound.clone()));
    assert_eq!(tasks.for_worktree(1, (0, 42)).unwrap(), None);
    let intent = serde_json::json!({"operation":"once","merge":"verified"});
    assert!(tasks.begin_release(1, login, &unknown, &intent).is_err());
    assert!(tasks.begin_release(1, login + 1, &bound, &intent).is_err());
    let pending = tasks.begin_release(1, login, &bound, &intent).unwrap();
    assert!(tasks.begin_release(1, login, &bound, &intent).is_err());
    assert!(tasks.finish_creation(1, login, &pending, result).is_err());
    drop(store);
    let store = Store::open_initialized(&db).unwrap();
    store.recover_on_startup(2).unwrap();
    let tasks = store.development_tasks();
    assert_eq!(tasks.release(1, &pending).unwrap(), Some(intent.clone()));
    assert_eq!(
        tasks.for_worktree(1, (1, 50)).unwrap().unwrap().phase,
        Phase::Unknown
    );
    assert!(
        tasks
            .finish_release(
                1,
                login,
                &pending,
                &serde_json::json!({"operation":"other"})
            )
            .is_err()
    );
    tasks.finish_release(1, login, &pending, &intent).unwrap();
    assert!(tasks.for_worktree(1, (1, 50)).unwrap().is_none());
    assert!(tasks.begin_release(1, login, &bound, &intent).is_err());
}

#[test]
fn one_device_runs_confirmed_requests_in_order_and_retains_an_unverified_holder() {
    use clowder_protocol::{CheckReport, CheckResult, WorktreeVersion};
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    Connection::open(&path).unwrap().execute_batch("
        UPDATE pairing_invitations SET created_by_account_id=1 WHERE environment_id='env2';
        UPDATE chat_sessions SET account_id=1, directory='/other', canonical_directory='/other' WHERE id='peer';
    ").unwrap();
    let store = Store::open_initialized(&path).unwrap();
    let login = store
        .create_login_session(1, &[1; 32], "csrf", 0, i64::MAX)
        .unwrap();
    let mut tasks = store.development_tasks();
    let first = tasks.bind(1, login, "one", &target()).unwrap().task;
    let mut other = target();
    other.ticket.number = 552;
    other.ticket.ticket_id = 99;
    other.binding.worktree = (1, 6);
    other.binding.git_dir = (1, 7);
    other.binding.session_id = "peer".into();
    other.binding.environment_id = "env2".into();
    other.binding.directory = "/other".into();
    other.binding.branch = "feat/second".into();
    let second = tasks.bind(1, login, "two", &other).unwrap().task;
    let version = WorktreeVersion {
        head: "a".repeat(40),
        tree: "b".repeat(40),
        manifest: "c".repeat(64),
    };
    let a = tasks
        .begin_check(1, login, "check-a", &first, &version)
        .unwrap();
    let b = tasks
        .begin_check(1, login, "check-b", &second, &version)
        .unwrap();
    assert!(
        tasks
            .begin_check(1, login, "check-a", &second, &version)
            .is_err()
    );
    let failed = CheckReport {
        result: CheckResult::Finished,
        started_ms: Some(7),
        ended_ms: Some(12),
        elapsed_ms: Some(5),
        exit_code: Some(1),
        summary: Default::default(),
    };
    assert!(tasks.finish_check(1, &b, Some(&failed)).is_err());

    let acquire =
        |task: &DevelopmentTask| tasks.acquire_resource(1, login, task, &task.request_id, None);
    assert!(acquire(&b).is_err());
    assert!(
        tasks
            .acquire_resource(1, login + 1, &a, "check-a", None)
            .is_err()
    );
    acquire(&a).unwrap();
    assert!(acquire(&a).is_err());
    assert!(acquire(&b).is_err());
    let (_, status) = tasks.check_snapshot(1, &b).unwrap();
    assert_eq!(status["active"], 2);
    assert_eq!(status["holder"]["number"], 548);
    assert!(status["latest"]["elapsed_ms"].is_null());
    tasks.finish_check(1, &a, Some(&failed)).unwrap();
    acquire(&b).unwrap();
    let c = tasks
        .begin_check(
            1,
            login,
            "retry",
            &tasks.current(1, &a.task_id).unwrap().unwrap(),
            &version,
        )
        .unwrap();
    tasks.finish_check(1, &b, None).unwrap();
    assert!(!tasks.at_front(1, &c.request_id).unwrap());
    drop(store);
    let store = Store::open_initialized(&path).unwrap();
    store.recover_on_startup(1).unwrap();
    let tasks = store.development_tasks();
    let (_, status) = tasks.check_snapshot(1, &a).unwrap();
    assert_eq!(status["holder"]["number"], 552);
    assert_eq!(status["holder"]["uncertain"], true);
    assert_eq!(status["latest"]["ended"], true);
    assert_eq!(
        tasks.checks(1, &c).unwrap()[1]
            .report
            .as_ref()
            .unwrap()
            .result,
        CheckResult::NotRun
    );
    assert!(tasks.finish_check(1, &b, Some(&failed)).is_err());

    let unknown = tasks.current(1, &b.task_id).unwrap().unwrap();
    assert_eq!(
        tasks
            .cancel_resource(1, login, &unknown, "check-b", CancelTarget::Check)
            .unwrap(),
        "uncertain"
    );
    assert_eq!(
        tasks
            .cancel_resource(
                1,
                login,
                &tasks.current(1, &a.task_id).unwrap().unwrap(),
                "retry",
                CancelTarget::Check
            )
            .unwrap(),
        "not_dispatched"
    );
    let release =
        |report| tasks.confirm_resource_end(1, login, &unknown, ResourceReceipt::Check(&report));
    assert!(release(CheckReport::unknown()).is_err());
    let mut terminal = failed.clone();
    terminal.result = CheckResult::Unknown;
    terminal.exit_code = Some(143);
    assert!(release(terminal.clone()).is_err());
    terminal.exit_code = Some(1);
    release(terminal).unwrap();
    assert!(release(failed).is_err());
    assert_eq!(
        tasks.current(1, &b.task_id).unwrap().unwrap().phase,
        Phase::Unknown
    );
    let (history, status) = tasks.check_snapshot(1, &b).unwrap();
    assert!(status["holder"].is_null());
    assert_eq!(status["latest"]["ended"], true);
    assert_eq!(
        history[0].report.as_ref().unwrap().result,
        CheckResult::Unknown
    );
}

#[test]
fn batch_connections_reserve_each_selected_ticket_once_and_keep_uncertain_slots() {
    use batch::{Entry, Status};
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let store = Store::open_initialized(&path).unwrap();
    let tasks = store.development_tasks();
    let login = store
        .create_login_session(1, &[1; 32], "alice", 0, i64::MAX)
        .unwrap();
    let queue = [1, 2, 3, 4, 5, 6].map(|n| {
        let mut t = target();
        t.ticket.number = n;
        t.ticket.ticket_id = n + 100;
        let b = &mut t.binding;
        b.session_id = format!("dev_{n:032x}");
        b.instance_id = "isolated".into();
        b.worktree = (0, n as u64 + 100);
        b.git_dir = b.worktree;
        b.branch = format!("task-{n}");
        b.directory = format!("/work/{n}");
        let entry = Entry {
            control: Default::default(),
            id: "selected".into(),
            slots: 2,
            dependencies: match n {
                3 => vec![1],
                6 => vec![2],
                _ => vec![],
            },
            files: vec![if n == 4 {
                "file-1".into()
            } else {
                format!("file-{n}")
            }],
            status: Status::Queued,
            claim: Claim {
                request_id: format!("claim-{n}"),
                bound_request: format!("bind-{n}"),
                repo: "demo/client".into(),
                digest: "ticket".into(),
                actor: "worker".into(),
                actor_id: 7,
                comment: "claim".into(),
            },
        };
        (
            t,
            Creation {
                login,
                digest: "ticket".into(),
                confirmation_hash: "once".into(),
                registration: "same".into(),
                result: None,
                batch: Some(entry),
            },
        )
    });
    tasks.start_batch(1, &queue).unwrap();
    assert!(tasks.start_batch(1, &queue).is_err());
    let rows = tasks.batch(1, 7).unwrap();
    assert_eq!(rows.len(), 6);
    assert!(tasks.batch(2, 7).unwrap().is_empty());
    let barrier = std::sync::Barrier::new(2);
    let a = &rows[0];
    let active = std::thread::scope(|scope| {
        let results = [0, 1]
            .map(|_| {
                let store = Store::open_initialized(&path).unwrap();
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    store
                        .development_tasks()
                        .batch_transition(1, a, Status::Active)
                })
            })
            .map(|thread| thread.join().unwrap());
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        results.into_iter().find_map(Result::ok).unwrap()
    });
    assert!(tasks.batch_transition(1, &rows[2], Status::Active).is_err());
    assert!(tasks.batch_transition(1, &rows[3], Status::Active).is_err());
    let b = tasks.batch_transition(1, &rows[1], Status::Active).unwrap();
    let mut b = tasks
        .finish_creation(
            1,
            login,
            &b,
            Some(clowder_protocol::WorktreeResult::Created {
                worktree: (1, 45),
                git_dir: (1, 46),
            }),
        )
        .unwrap();
    let plan = b.entry().unwrap().claim.clone();
    let mut wrong = plan.clone();
    wrong.comment.push('!');
    let mut writes = store.development_tasks();
    assert!(
        writes
            .claim(1, login, &b, &wrong, ClaimEffect::Assign)
            .is_err()
    );
    assert!(
        writes
            .claim(1, login, &b, &plan, ClaimEffect::Comment)
            .is_err()
    );
    for effect in [
        ClaimEffect::Assign,
        ClaimEffect::AddProgress,
        ClaimEffect::RemoveReady,
        ClaimEffect::Comment,
    ] {
        let sent = writes.claim(1, login, &b, &plan, effect).unwrap().task;
        assert!(tasks.batch_transition(1, &sent, Status::Released).is_err());
        b = writes
            .settle(
                1,
                &sent,
                if effect == ClaimEffect::Comment {
                    Outcome::Commented(70)
                } else {
                    Outcome::Succeeded
                },
            )
            .unwrap();
        assert_eq!(b.attempt_id, rows[1].attempt_id);
    }
    assert!(tasks.batch_transition(1, &rows[4], Status::Active).is_err());
    let review = tasks.batch_transition(1, &b, Status::Review).unwrap();
    assert!(tasks.batch_transition(1, &rows[4], Status::Active).is_err());
    let rework = tasks.batch_transition(1, &review, Status::Rework).unwrap();
    assert_eq!(rework.target, b.target);
    tasks
        .batch_transition(1, &rework, Status::Released)
        .unwrap();
    assert!(
        rows[5]
            .wait_reason(&tasks.batch(1, 7).unwrap())
            .unwrap()
            .contains("#2")
    );
    assert!(
        tasks
            .batch_transition(
                1,
                &b,
                Status::Merged {
                    commit: "commit".into(),
                    tree: "tree".into()
                }
            )
            .is_err()
    );
    assert!(tasks.batch_transition(1, &rows[5], Status::Active).is_err());
    // A dispatch that won before the pause can still settle.
    let peer = Store::open_initialized(&path).unwrap();
    let controls = peer.development_tasks();
    let pause = |task: &DevelopmentTask, paused| controls.set_batch_paused(1, login, task, paused);
    assert!(
        controls
            .set_batch_paused(1, login + 1, &rows[4], true)
            .is_err()
    );
    pause(&rows[4], true).unwrap();
    let paused = tasks.batch(1, 7).unwrap();
    assert!(tasks.batch_transition(1, &rows[4], Status::Active).is_err());
    assert!(
        tasks
            .batch_transition(1, &paused[4], Status::Active)
            .is_err()
    );
    let uncertain = tasks.finish_creation(1, login, &active, None).unwrap();
    pause(&paused[4], false).unwrap();
    let resumed = tasks.batch(1, 7).unwrap();
    pause(&resumed[4], true).unwrap();
    assert!(pause(&paused[4], false).is_err());
    assert!(
        tasks
            .batch_transition(1, &resumed[4], Status::Active)
            .is_err()
    );
    let paused_again = tasks.batch(1, 7).unwrap();
    pause(&paused_again[4], false).unwrap();
    assert!(tasks.batch_transition(1, &rows[4], Status::Active).is_err());
    let current = tasks.batch(1, 7).unwrap();
    let dispatched = tasks
        .batch_transition(1, &current[4], Status::Active)
        .unwrap();

    assert!(
        tasks
            .batch_transition(1, &uncertain, Status::Released)
            .is_err()
    );
    assert!(
        tasks
            .batch_transition(1, &current[2], Status::Active)
            .is_err()
    );
    // The second dispatch is paused between the remote effect and its receipt.
    let e = tasks
        .finish_creation(
            1,
            login,
            &dispatched,
            Some(clowder_protocol::WorktreeResult::Created {
                worktree: (1, 55),
                git_dir: (1, 56),
            }),
        )
        .unwrap();
    let plan = &e.entry().unwrap().claim;
    let sent = writes
        .claim(1, login, &e, plan, ClaimEffect::Assign)
        .unwrap()
        .task;
    pause(&current[2], true).unwrap();
    let reopened = Store::open_initialized(&path).unwrap();
    reopened.recover_on_startup(1).unwrap();
    let db = reopened.development_tasks();
    let recovered = db.batch(1, 7).unwrap();
    assert!(recovered[2].entry().unwrap().control.paused);
    assert_eq!(recovered[2].entry().unwrap().control.revision, 5);
    let pending = &recovered[4];
    assert_eq!(pending.phase, Phase::Unknown);
    assert!(writes.settle(1, &sent, Outcome::Succeeded).is_err());
    let recover = |task, login, status| db.reconcile_batch_claim(1, login, task, None, status);
    assert!(recover(&sent, login, Status::Unverified).is_err());
    assert!(recover(pending, login, Status::Released).is_err());
    let other = store
        .create_login_session(1, &[2; 32], "alice", 0, i64::MAX)
        .unwrap();
    assert!(recover(pending, other, Status::Unverified).is_err());
    let verified = recover(pending, login, Status::Unverified).unwrap();
    assert_eq!(verified.phase, Phase::Confirmed);
    assert_eq!(verified.target, pending.target);
    assert_eq!(verified.revision, pending.revision + 1);
    assert_eq!(verified.request_id, sent.request_id);
    assert!(verified.entry().unwrap().status.occupies());
    assert!(
        writes
            .claim(1, login, &verified, plan, ClaimEffect::AddProgress)
            .is_err()
    );
    assert!(recover(pending, login, Status::Unverified).is_err());
    assert_eq!(
        recover(&verified, login, Status::Unverified).unwrap(),
        verified
    );
}

#[test]
fn cancelling_a_queued_check_preserves_its_receipt_and_allows_a_new_request() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let store = Store::open_initialized(&path).unwrap();
    let login = store
        .create_login_session(1, &[1; 32], "csrf", 0, i64::MAX)
        .unwrap();
    let mut tasks = store.development_tasks();
    let bound = tasks.bind(1, login, "bound", &target()).unwrap().task;
    let version = clowder_protocol::WorktreeVersion {
        head: "a".repeat(40),
        tree: "b".repeat(40),
        manifest: "c".repeat(64),
    };
    let queued = tasks
        .begin_check(1, login, "queued", &bound, &version)
        .unwrap();
    let cancel =
        |user, session, task, action| tasks.cancel_resource(user, session, task, "queued", action);
    assert!(cancel(2, login, &queued, CancelTarget::Check).is_err());
    assert!(cancel(1, login + 1, &queued, CancelTarget::Check).is_err());
    assert!(cancel(1, login, &bound, CancelTarget::Check).is_err());
    assert!(cancel(1, login, &queued, CancelTarget::Push).is_err());
    assert!(tasks.at_front(1, "queued").unwrap());
    assert_eq!(
        cancel(1, login, &queued, CancelTarget::Check).unwrap(),
        "cancelled"
    );
    assert!(
        tasks
            .acquire_resource(1, login, &queued, "queued", None)
            .is_err()
    );
    let ready = tasks.current(1, &bound.task_id).unwrap().unwrap();
    assert_eq!(
        cancel(1, login, &ready, CancelTarget::Check).unwrap(),
        "cancelled"
    );
    assert_eq!(tasks.current(1, &bound.task_id).unwrap().unwrap(), ready);
    let next = tasks
        .begin_check(1, login, "next", &ready, &version)
        .unwrap();
    assert_eq!(
        cancel(1, login, &next, CancelTarget::Check).unwrap(),
        "cancelled"
    );
    tasks
        .acquire_resource(1, login, &next, "next", None)
        .unwrap();
    assert_eq!(
        tasks
            .cancel_resource(1, login, &next, "next", CancelTarget::Check)
            .unwrap(),
        "acquired"
    );
    let (history, status) = tasks.check_snapshot(1, &next).unwrap();
    assert!(history[0].cancelled);
    assert_eq!(
        history[0].report.as_ref().unwrap().result,
        clowder_protocol::CheckResult::NotRun
    );
    assert!(!history[1].cancelled);
    assert_eq!(status["holder"]["number"], 548);
    assert_eq!(status["latest"]["ended"], false);
}

#[test]
fn cancellation_and_dequeue_on_two_connections_have_exactly_one_winner() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path());
    let store = Store::open_initialized(&path).unwrap();
    let peer = Store::open_initialized(&path).unwrap();
    let login = store
        .create_login_session(1, &[1; 32], "csrf", 0, i64::MAX)
        .unwrap();
    let mut db = store.development_tasks();
    let task = db.bind(1, login, "bound", &target()).unwrap().task;
    let version = clowder_protocol::WorktreeVersion {
        head: "a".repeat(40),
        tree: "b".repeat(40),
        manifest: "c".repeat(64),
    };
    let sent = db.begin_check(1, login, "check", &task, &version).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let (acquired, cancellation) = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            barrier.wait();
            peer.development_tasks()
                .acquire_resource(1, login, &sent, "check", None)
        });
        barrier.wait();
        let result = db
            .cancel_resource(1, login, &sent, "check", CancelTarget::Check)
            .unwrap();
        (worker.join().unwrap(), result)
    });
    let (history, resource) = db.check_snapshot(1, &sent).unwrap();
    match cancellation {
        "cancelled" => {
            assert!(matches!(acquired, Err(StoreError::RequestConflict)));
            assert!(resource["holder"].is_null());
            assert!(history[0].cancelled);
        }
        "acquired" => {
            acquired.unwrap();
            assert_eq!(resource["holder"]["number"], 548);
            assert!(!history[0].cancelled);
        }
        other => panic!("unexpected race outcome {other}"),
    }
}
