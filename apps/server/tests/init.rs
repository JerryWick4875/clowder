use std::io::Write;
use std::process::{Command, Stdio};

use rusqlite::Connection;

const BIN: &str = env!("CARGO_BIN_EXE_clowder-server");

fn run_init(db: &std::path::Path, args: &[&str], stdin: &str) -> std::process::Output {
    run_init_command(Command::new(BIN), db, args, stdin)
}

fn run_init_command(
    mut cmd: Command,
    db: &std::path::Path,
    args: &[&str],
    stdin: &str,
) -> std::process::Output {
    let mut child = cmd
        .arg("init")
        .arg("--database")
        .arg(db)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    child.wait_with_output().unwrap()
}

fn hash_for(db: &std::path::Path, username: &str) -> Option<String> {
    if !db.exists() {
        return None;
    }
    let conn = Connection::open(db).unwrap();
    conn.query_row(
        "SELECT password_hash FROM accounts WHERE username = ?1",
        [username],
        |row| row.get(0),
    )
    .ok()
}

#[test]
fn init_creates_persistent_argon2id_account_from_stdin_without_echoing_password() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("clowder.db");
    let password = "correct horse battery";
    let output = run_init(&db, &["--username", "alice"], password);

    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stdout.contains(password));
    assert!(!stderr.contains(password));
    assert!(db.exists(), "database should be created");

    let hash = hash_for(&db, "alice").expect("account row should exist");
    assert!(
        hash.starts_with("$argon2id$v=19$"),
        "unexpected hash format: {hash}"
    );
    assert!(!hash.contains(password));
    assert_ne!(hash, password);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&db).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "database file should only be readable by owner"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn init_reports_sqlite_write_failure_without_publishing_a_partial_database() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("clowder.db");
    // Limit only this child. Ignoring SIGXFSZ lets SQLite see EFBIG from the write.
    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        r#"trap '' XFSZ && ulimit -f 16 && exec "$@""#,
        "sh",
        BIN,
    ]);
    let password = "synthetic test input";
    let output = run_init_command(cmd, &db, &[], password);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("SQLite error: disk I/O error"), "{stderr}");
    assert!(stderr.contains("stage=open_for_init"), "{stderr}");
    assert!(stderr.contains("sqlite_extended_code=778"), "{stderr}");
    assert!(!stderr.contains(password));
    assert!(!String::from_utf8_lossy(&output.stdout).contains(password));
    assert!(!db.exists());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

    let retry = run_init(&db, &[], password);
    assert!(retry.status.success());
    assert!(hash_for(&db, "admin").is_some());
}

#[test]
fn init_reports_missing_directory_before_sqlite_opens() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("missing/clowder.db");
    let output = run_init(&db, &[], "synthetic test input");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("I/O error:"), "{stderr}");
    assert!(stderr.contains("stage=open_for_init"), "{stderr}");
    assert!(!stderr.contains("sqlite_extended_code="));
    assert!(!db.exists());
}

#[test]
fn init_refuses_to_replace_an_existing_account() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("clowder.db");
    let first = run_init(&db, &["--username", "alice"], "first password value");
    assert_eq!(first.status.code(), Some(0));
    let original = hash_for(&db, "alice").unwrap();

    let second = run_init(&db, &["--username", "bob"], "second password value");
    assert_ne!(second.status.code(), Some(0));
    let stdout = String::from_utf8(second.stdout).unwrap();
    let stderr = String::from_utf8(second.stderr).unwrap();
    assert!(!stdout.contains("second password value"));
    assert!(!stderr.contains("second password value"));
    assert!(
        stderr.contains("已初始化"),
        "error should explain existing account: {stderr}"
    );
    assert_eq!(hash_for(&db, "alice").unwrap(), original);
    assert!(hash_for(&db, "bob").is_none());
}

#[test]
fn init_rejects_password_argument_and_never_echoes_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("clowder.db");
    let secret = "do-not-accept-as-argument";
    for arg in [format!("--password={secret}"), "--password".to_string()] {
        let mut cmd = Command::new(BIN);
        cmd.arg("init")
            .arg("--database")
            .arg(&db)
            .arg("--username")
            .arg("alice");
        if arg == "--password" {
            cmd.arg("--password").arg(secret);
        } else {
            cmd.arg(&arg);
        }
        let output = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("--help"));
        assert!(
            !stderr.contains(secret),
            "error must not echo password: {stderr}"
        );
    }
    assert!(hash_for(&db, "alice").is_none());
}

#[test]
fn init_rejects_empty_or_short_password_and_leaves_no_account() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("clowder.db");
    for password in ["", "short\n"] {
        let output = run_init(&db, &["--username", "alice"], password);
        assert_ne!(output.status.code(), Some(0));
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(!stdout.contains("short"));
        assert!(!stderr.contains("short"));
        assert!(
            stderr.contains("密码"),
            "error should mention password: {stderr}"
        );
    }
    assert!(hash_for(&db, "alice").is_none());

    let ok = run_init(&db, &["--username", "alice"], "a valid password");
    assert_eq!(ok.status.code(), Some(0));
    assert!(hash_for(&db, "alice").is_some());
}

#[test]
fn init_defaults_to_local_admin_account_name() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("clowder.db");
    let output = run_init(&db, &[], "a valid password");
    assert_eq!(output.status.code(), Some(0));
    assert!(hash_for(&db, "admin").is_some());
}

#[test]
fn init_counts_unicode_characters_as_documented_and_keeps_byte_limits() {
    let dir = tempfile::tempdir().unwrap();

    let db = dir.path().join("password.db");
    let seven = "密".repeat(7);
    let output = run_init(&db, &["--username", "alice"], &format!("{seven}\n"));
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("8 个字符"), "stderr: {stderr}");
    assert!(
        !stderr.contains(&seven),
        "error must not echo password: {stderr}"
    );
    assert!(hash_for(&db, "alice").is_none());

    let eight = "密".repeat(8);
    let output = run_init(&db, &["--username", "alice"], &(eight + "\n"));
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(hash_for(&db, "alice").is_some());

    let db_filter = dir.path().join("filter.db");
    let long_password = "a".repeat(1025);
    let output = run_init(&db_filter, &["--username", "alice"], &long_password);
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("1024 字节"), "stderr: {stderr}");
    assert!(!stderr.contains(&long_password));
    assert!(hash_for(&db_filter, "alice").is_none());

    let max_password = "a".repeat(1024);
    let output = run_init(&db_filter, &["--username", "alice"], &max_password);
    assert_eq!(output.status.code(), Some(0));
    assert!(hash_for(&db_filter, "alice").is_some());

    let db_user = dir.path().join("username.db");
    let too_long = "用".repeat(65);
    let output = run_init(&db_user, &["--username", &too_long], "a valid password");
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("64 个字符"), "stderr: {stderr}");
    assert!(hash_for(&db_user, &too_long).is_none());

    let max_username = "用".repeat(64);
    let output = run_init(&db_user, &["--username", &max_username], "a valid password");
    assert_eq!(output.status.code(), Some(0));
    assert!(hash_for(&db_user, &max_username).is_some());
}

#[cfg(unix)]
fn file_mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(unix)]
fn set_file_mode(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn init_rejects_existing_empty_file_without_changing_content_or_mode() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("empty.db");
    std::fs::write(&db, b"").unwrap();
    #[cfg(unix)]
    set_file_mode(&db, 0o644);

    let output = run_init(&db, &["--username", "alice"], "a valid password");
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("拒绝") && stderr.contains("保持不变"),
        "stderr: {stderr}"
    );
    assert!(hash_for(&db, "alice").is_none());
    assert_eq!(std::fs::read(&db).unwrap(), b"");
    #[cfg(unix)]
    assert_eq!(file_mode(&db), 0o644, "existing file mode must not change");
}

#[test]
fn init_rejects_unrelated_databases_without_touching_content_version_or_mode() {
    let dir = tempfile::tempdir().unwrap();
    for (name, setup) in [
        (
            "version0.db",
            "CREATE TABLE keep_me (id INTEGER PRIMARY KEY, note TEXT);
             INSERT INTO keep_me (note) VALUES ('untouched');",
        ),
        (
            "version0-sqlite1.db",
            "CREATE TABLE sqlite1 (id INTEGER PRIMARY KEY, note TEXT);
             INSERT INTO sqlite1 (note) VALUES ('untouched');",
        ),
        (
            "version1-unrelated.db",
            "CREATE TABLE keep_me (id INTEGER PRIMARY KEY, note TEXT);
             INSERT INTO keep_me (note) VALUES ('untouched');
             PRAGMA user_version = 1;",
        ),
        (
            "version1-pseudo.db",
            "CREATE TABLE accounts (id INTEGER PRIMARY KEY, username TEXT);
             CREATE TABLE login_sessions (id INTEGER PRIMARY KEY, csrf_token TEXT);
             CREATE TABLE environments (id TEXT PRIMARY KEY, name TEXT);
             PRAGMA user_version = 1;",
        ),
    ] {
        let db = dir.path().join(name);
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(setup).unwrap();
        }
        #[cfg(unix)]
        set_file_mode(&db, 0o644);
        let bytes_before = std::fs::read(&db).unwrap();
        #[cfg(unix)]
        let mode_before = file_mode(&db);

        let output = run_init(&db, &["--username", "alice"], "a valid password");
        assert_ne!(output.status.code(), Some(0), "{name} must be rejected");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains("拒绝") && stderr.contains("保持不变"),
            "{name} stderr: {stderr}"
        );
        assert!(!stderr.contains("已初始化"), "{name} stderr: {stderr}");
        assert_eq!(std::fs::read(&db).unwrap(), bytes_before, "{name} content");
        #[cfg(unix)]
        assert_eq!(file_mode(&db), mode_before, "{name} mode");

        let conn = Connection::open(&db).unwrap();
        let has_accounts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = 'accounts'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        if name.starts_with("version0") {
            let version: i64 = conn
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .unwrap();
            assert_eq!(has_accounts, 0);
            assert_eq!(version, 0);
        }
        if name == "version0-sqlite1.db" {
            let note: String = conn
                .query_row("SELECT note FROM sqlite1 WHERE id = 1", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(note, "untouched");
        } else if name != "version1-pseudo.db" {
            let note: String = conn
                .query_row("SELECT note FROM keep_me WHERE id = 1", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(note, "untouched");
        }
    }
}

#[test]
fn init_reports_already_initialized_for_valid_database_and_preserves_mode() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("clowder.db");
    let first = run_init(&db, &["--username", "alice"], "first password value");
    assert_eq!(first.status.code(), Some(0));
    let original = hash_for(&db, "alice").unwrap();
    #[cfg(unix)]
    {
        set_file_mode(&db, 0o640);
        let mode_before = file_mode(&db);
        let second = run_init(&db, &["--username", "bob"], "second password value");
        assert_ne!(second.status.code(), Some(0));
        let stderr = String::from_utf8(second.stderr).unwrap();
        assert!(stderr.contains("已初始化"), "stderr: {stderr}");
        assert!(!stderr.contains("无法识别"), "stderr: {stderr}");
        assert_eq!(file_mode(&db), mode_before);
        assert_eq!(hash_for(&db, "alice").unwrap(), original);
        assert!(hash_for(&db, "bob").is_none());
    }
}

#[test]
fn concurrent_init_allows_only_one_success_without_unknown_version_error() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("race.db");
    let mut children = Vec::new();
    for (index, username) in ["alice", "bob", "carol", "dave"].into_iter().enumerate() {
        let mut child = Command::new(BIN)
            .arg("init")
            .arg("--database")
            .arg(&db)
            .arg("--username")
            .arg(username)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(format!("valid password {index}\n").as_bytes())
            .unwrap();
        children.push(child);
    }
    let mut successes = 0;
    let mut failures = 0;
    for child in children {
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        if output.status.success() {
            successes += 1;
            assert!(stderr.is_empty(), "successful init wrote stderr: {stderr}");
        } else {
            failures += 1;
            assert!(stderr.contains("已初始化"), "stderr: {stderr}");
            assert!(!stderr.contains("无法识别"), "stderr: {stderr}");
        }
    }
    assert_eq!(successes, 1, "exactly one init must succeed");
    assert_eq!(failures, 3);
    let conn = Connection::open(&db).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 12);
    let accounts: i64 = conn
        .query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(accounts, 1);
    #[cfg(unix)]
    assert_eq!(file_mode(&db), 0o600);
}

#[cfg(unix)]
fn wal_file_mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn sqlite_sidecar(db: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let mut name = db.as_os_str().to_os_string();
    name.push(suffix);
    std::path::PathBuf::from(name)
}

#[test]
fn init_rejects_wal_unrelated_database_without_checkpointing_or_removing_sidecars() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("wal-unrelated.db");
    let wal = sqlite_sidecar(&db, "-wal");
    let shm = sqlite_sidecar(&db, "-shm");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA wal_autocheckpoint = 0;
         CREATE TABLE keep_me (id INTEGER PRIMARY KEY, note TEXT);
         INSERT INTO keep_me (note) VALUES ('main');
         PRAGMA user_version = 1;
         PRAGMA wal_checkpoint(TRUNCATE);
         INSERT INTO keep_me (note) VALUES ('in-wal');",
    )
    .unwrap();
    assert!(
        wal.is_file() && shm.is_file(),
        "WAL fixture sidecars must exist"
    );
    #[cfg(unix)]
    {
        set_file_mode(&db, 0o640);
        set_file_mode(&wal, 0o600);
        set_file_mode(&shm, 0o644);
    }
    let before = [
        std::fs::read(&db).unwrap(),
        std::fs::read(&wal).unwrap(),
        std::fs::read(&shm).unwrap(),
    ];
    #[cfg(unix)]
    let modes_before = [wal_file_mode(&db), wal_file_mode(&wal), wal_file_mode(&shm)];

    let output = run_init(&db, &["--username", "alice"], "a valid password");
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("拒绝") && stderr.contains("保持不变"),
        "stderr: {stderr}"
    );
    assert!(wal.exists(), "existing -wal sidecar must not be deleted");
    assert!(shm.exists(), "existing -shm sidecar must not be deleted");
    let after = [
        std::fs::read(&db).unwrap(),
        std::fs::read(&wal).unwrap(),
        std::fs::read(&shm).unwrap(),
    ];
    assert_eq!(
        after, before,
        "init must not checkpoint or modify WAL database"
    );
    #[cfg(unix)]
    assert_eq!(
        [wal_file_mode(&db), wal_file_mode(&wal), wal_file_mode(&shm)],
        modes_before,
        "existing permissions must be preserved"
    );
    drop(conn);
}

#[test]
fn init_rejects_wal_current_v2_database_with_future_wal_version_without_touching_files() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("wal-current-v2.db");
    let created = run_init(&db, &["--username", "alice"], "a valid password");
    assert_eq!(created.status.code(), Some(0));
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("DELETE FROM accounts;").unwrap();
    }
    let wal = sqlite_sidecar(&db, "-wal");
    let shm = sqlite_sidecar(&db, "-shm");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA wal_autocheckpoint = 0;
         PRAGMA user_version = 4;",
    )
    .unwrap();
    assert!(
        wal.is_file() && shm.is_file(),
        "WAL fixture sidecars must exist"
    );
    let main_header = std::fs::read(&db).unwrap();
    assert_eq!(&main_header[18..20], &[2, 2], "main header must be WAL");
    #[cfg(unix)]
    {
        set_file_mode(&db, 0o640);
        set_file_mode(&wal, 0o600);
        set_file_mode(&shm, 0o644);
    }
    let before = [
        std::fs::read(&db).unwrap(),
        std::fs::read(&wal).unwrap(),
        std::fs::read(&shm).unwrap(),
    ];
    #[cfg(unix)]
    let modes_before = [wal_file_mode(&db), wal_file_mode(&wal), wal_file_mode(&shm)];

    let output = run_init(&db, &["--username", "bob"], "another valid password");
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("WAL"), "stderr: {stderr}");
    assert!(stderr.contains("不支持"), "stderr: {stderr}");
    assert!(stderr.contains("保持不变"), "stderr: {stderr}");
    assert!(wal.exists(), "existing -wal sidecar must not be deleted");
    assert!(shm.exists(), "existing -shm sidecar must not be deleted");
    let after = [
        std::fs::read(&db).unwrap(),
        std::fs::read(&wal).unwrap(),
        std::fs::read(&shm).unwrap(),
    ];
    assert_eq!(
        after, before,
        "init must not checkpoint or modify a WAL database"
    );
    #[cfg(unix)]
    assert_eq!(
        [wal_file_mode(&db), wal_file_mode(&wal), wal_file_mode(&shm)],
        modes_before,
        "existing permissions must be preserved"
    );
    drop(conn);
}
