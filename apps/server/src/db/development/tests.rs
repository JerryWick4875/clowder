use super::*;
use std::fs;

fn snapshot(dir: &Path) -> std::path::PathBuf {
    let source = dir.join("clowder.db");
    let (store, _) = Store::open_for_init(&source).unwrap();
    store.create_initial_account("alice", "unused", 0).unwrap();
    source
}

#[test]
fn upgrades_only_an_initialized_v11_copy_and_rechecks_it_before_recovery() {
    let dir = private_dir();
    let source = snapshot(dir.path());
    let original = fs::read(&source).unwrap();
    let out = dir.path().join("private");
    assert!(prepare_copy(&source, &out).is_err());
    assert!(DevelopmentTasks::restart(&source).is_err());
    publish(File::open(&source).unwrap(), &out).unwrap();
    let copy = out.join("clowder.db");
    let tasks = DevelopmentTasks::restart(&copy).unwrap();
    assert_eq!(tasks.by_request(1, "missing").unwrap(), None);
    drop(tasks);
    assert_eq!(fs::read(&source).unwrap(), original);
    assert!(Store::open_initialized(&source).is_ok());
    assert!(Store::open_initialized(&copy).is_err());
    let conn = Connection::open(&copy).unwrap();
    assert_eq!(
        conn.query_row("SELECT username FROM accounts", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "alice"
    );
    conn.execute("DROP INDEX active_worktree", []).unwrap();
    assert!(DevelopmentTasks::restart(&copy).is_err());
    Connection::open(&source)
        .unwrap()
        .execute("CREATE TABLE unexpected(id)", [])
        .unwrap();
    let rejected = dir.path().join("rejected");
    assert!(publish(File::open(&source).unwrap(), &rejected).is_err());
    assert!(!rejected.exists());
}

fn private_dir() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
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
    drop(conn);
    let out = dir.join("private");
    publish(File::open(source).unwrap(), &out).unwrap();
    out.join("clowder.db")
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
    let dir = private_dir();
    let path = fixture(dir.path());
    let barrier = std::sync::Barrier::new(2);
    let winner = std::thread::scope(|scope| {
        let results = ["one", "two"]
            .map(|id| {
                let barrier = &barrier;
                let mut db = DevelopmentTasks::restart(&path).unwrap();
                scope.spawn(move || {
                    barrier.wait();
                    db.record(1, id, &target(), Change::Start)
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
    let mut db = DevelopmentTasks::restart(&path).unwrap();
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
    let dir = private_dir();
    let path = fixture(dir.path());
    let mut db = DevelopmentTasks::restart(&path).unwrap();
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
    drop(db);

    let mut db = DevelopmentTasks::restart(&path).unwrap();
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
    drop(db);
    let db = DevelopmentTasks::restart(&path).unwrap();
    assert_eq!(db.current(1, &start.task_id).unwrap(), Some(unknown));
}

#[test]
fn only_the_current_verified_receipt_advances_the_attempt() {
    let dir = private_dir();
    let path = fixture(dir.path());
    let mut db = DevelopmentTasks::restart(&path).unwrap();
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
