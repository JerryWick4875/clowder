//! Daemon-side safe file tree/read integration and V02 security tests (ADR-0022).

use std::ffi::{CStr, CString, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use clowder_daemon::chat::ChatService;
use clowder_daemon::files::{
    BlockingWorkHook, FileOpError, FileService, PinnedAllowedRoot, ReadFileOutcome,
    safe_read_file_pinned,
};
use clowder_daemon::targets::{InstanceDef, current_system_account};
use clowder_protocol::{
    FILE_ACTION_READ, FILE_ACTION_TREE, FILE_READ_MAX_BYTES, FILE_REQUEST_TYPE, FILE_RESPONSE_TYPE,
    FILE_TREE_MAX_DEPTH, FILE_TREE_MAX_NODES, FileContentKind, FileRequest, FileTreeNodeKind,
    is_valid_sha256_hex, validate_file_response,
};
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

const PERMISSION_TEST_CHILD_ENV: &str = "CLOWDER_FILES_PERMISSION_TEST_CHILD";

/// Run a filtered test in a copy of this integration-test binary and assert
/// exactly one test executed and passed. Used by environment-shaping tests
/// (unprivileged uid, long `TMPDIR`) without mutating the parent test process.
fn run_filtered_self_test(
    exe: &Path,
    test_name: &str,
    configure: impl FnOnce(&mut Command),
) -> std::process::Output {
    let mut cmd = Command::new(exe);
    cmd.arg(test_name).arg("--exact").arg("--test-threads=1");
    configure(&mut cmd);
    let output = cmd.output().expect("spawn filtered self test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "filtered self test {test_name} failed ({:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    assert!(
        stdout.contains("1 passed; 0 failed"),
        "filtered self test {test_name} did not execute exactly one passing test:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    output
}

fn passwd_name_is_resolvable(passwd: &libc::passwd) -> bool {
    if passwd.pw_name.is_null() {
        return false;
    }
    // SAFETY: `pw_name` is a non-null NUL-terminated string from the passwd
    // lookup that wrote into caller-owned storage still alive here.
    let name = unsafe { CStr::from_ptr(passwd.pw_name) };
    matches!(name.to_str(), Ok(text) if !text.is_empty())
}

fn resolvable_non_root_account(name: &str) -> Option<(libc::uid_t, libc::gid_t)> {
    let name = CString::new(name).ok()?;
    let mut size = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    if size < 16_384 {
        size = 16_384;
    }
    let mut buffer = vec![0u8; size as usize];
    let mut passwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: `getpwnam_r` writes the passwd record and strings into the
    // caller-owned buffer/passwd and only reports a hit through `result`.
    let rc = unsafe {
        libc::getpwnam_r(
            name.as_ptr(),
            &mut passwd,
            buffer.as_mut_ptr() as *mut libc::c_char,
            buffer.len(),
            &mut result,
        )
    };
    if rc != 0
        || result.is_null()
        || passwd.pw_uid == 0
        || passwd.pw_gid == 0
        || !passwd_name_is_resolvable(&passwd)
    {
        return None;
    }
    // Confirm the `getpwuid_r` lookup used by `targets::current_system_account`
    // resolves the selected identity after setuid.
    if !uid_resolves_to_non_root_account(passwd.pw_uid, passwd.pw_gid) {
        return None;
    }
    Some((passwd.pw_uid, passwd.pw_gid))
}

fn uid_resolves_to_non_root_account(uid: libc::uid_t, gid: libc::gid_t) -> bool {
    let mut size = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    if size < 16_384 {
        size = 16_384;
    }
    let mut buffer = vec![0u8; size as usize];
    let mut passwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: `getpwuid_r` writes into caller-owned storage and reports a hit
    // only via the non-null `result` pointer.
    let rc = unsafe {
        libc::getpwuid_r(
            uid,
            &mut passwd,
            buffer.as_mut_ptr() as *mut libc::c_char,
            buffer.len(),
            &mut result,
        )
    };
    rc == 0
        && !result.is_null()
        && passwd.pw_uid == uid
        && passwd.pw_gid == gid
        && passwd.pw_uid != 0
        && passwd.pw_gid != 0
        && passwd_name_is_resolvable(&passwd)
}

fn unprivileged_ids() -> (libc::uid_t, libc::gid_t) {
    for name in ["nobody", "daemon", "bin", "games"] {
        if let Some(ids) = resolvable_non_root_account(name) {
            return ids;
        }
    }
    panic!("no resolvable non-root system account for permission tests");
}

/// Drop supplementary groups, primary gid, and uid before exec. Every step is
/// fail-closed: failures return an error so the spawn aborts before exec.
///
/// SAFETY: only async-signal-safe credential syscalls run in the forked child.
unsafe fn drop_to_unprivileged_identity(uid: libc::uid_t, gid: libc::gid_t) -> std::io::Result<()> {
    // SAFETY: called in the forked child before exec; all calls are
    // async-signal-safe credential/identity syscalls.
    unsafe {
        if libc::setgroups(0, std::ptr::null()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::setgid(gid) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::setuid(uid) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::getuid() != uid
            || libc::geteuid() != uid
            || libc::getgid() != gid
            || libc::getegid() != gid
        {
            return Err(std::io::Error::from_raw_os_error(libc::EPERM));
        }
        if libc::getuid() == 0 || libc::getgid() == 0 {
            return Err(std::io::Error::from_raw_os_error(libc::EPERM));
        }
        if libc::getgroups(0, std::ptr::null_mut()) != 0 {
            return Err(std::io::Error::from_raw_os_error(libc::EPERM));
        }
    }
    Ok(())
}

/// Root bypasses DAC permission checks, so the real 000/no-search scenarios
/// must run as a non-root uid. When already root, copy the test binary into a
/// short 0700 directory under `/tmp`, prepare the binary while the directory
/// stays private, then open only the traverse bit needed by the child and
/// re-exec only this test after dropping groups/gid/uid. Non-root runs execute
/// the body directly.
fn run_unprivileged_if_root(test_name: &str) -> bool {
    if std::env::var_os(PERMISSION_TEST_CHILD_ENV).is_some() {
        assert_ne!(
            unsafe { libc::geteuid() },
            0,
            "permission test child must run as non-root"
        );
        return false;
    }
    if unsafe { libc::geteuid() } != 0 {
        return false;
    }
    let (uid, gid) = unprivileged_ids();
    let staging = tempfile::Builder::new()
        .prefix("clw-perm-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .expect("create short root staging dir under /tmp");
    let staging_mode = std::fs::metadata(staging.path())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        staging_mode, 0o700,
        "root staging dir must be created private (0700), got {staging_mode:o}"
    );
    let binary = staging.path().join("files-test");
    std::fs::copy(std::env::current_exe().unwrap(), &binary).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    // The child only needs to traverse into the directory, not list it.
    std::fs::set_permissions(staging.path(), std::fs::Permissions::from_mode(0o711)).unwrap();
    run_filtered_self_test(&binary, test_name, |cmd| {
        cmd.current_dir("/tmp")
            .env_remove("TMPDIR")
            .env(PERMISSION_TEST_CHILD_ENV, "1");
        // SAFETY: only async-signal-safe credential setup syscalls run in the
        // forked child before exec; the closure captures only integer ids.
        unsafe {
            cmd.pre_exec(move || drop_to_unprivileged_identity(uid, gid));
        }
    });
    true
}

#[test]
fn unprivileged_ids_select_a_resolvable_non_root_account() {
    let (uid, gid) = unprivileged_ids();
    assert_ne!(uid, 0);
    assert_ne!(gid, 0);
    assert!(
        uid_resolves_to_non_root_account(uid, gid),
        "selected account uid={uid} gid={gid} must resolve via getpwuid_r"
    );
}

#[test]
fn dropped_identity_setup_fails_closed_before_exec() {
    let (uid, _gid) = unprivileged_ids();
    let mut cmd = Command::new("/bin/true");
    // `setgroups` fails with EPERM for a non-root test process; as root the
    // invalid gid `(gid_t)-1` is rejected by `setgid`. Either failure must
    // abort the spawn before exec instead of being swallowed.
    unsafe {
        cmd.pre_exec(move || drop_to_unprivileged_identity(uid, libc::gid_t::MAX));
    }
    let error = cmd
        .spawn()
        .expect_err("impossible credential drop must fail the spawn");
    assert!(
        matches!(error.raw_os_error(), Some(code) if code == libc::EPERM || code == libc::EINVAL),
        "unexpected credential drop error: {error}"
    );
}

/// Short temp root for Unix socket paths: `sun_path` is limited to 108 bytes,
/// so ignore a potentially long `TMPDIR` and prefer the standard short roots.
fn short_socket_tempdir() -> tempfile::TempDir {
    for base in ["/tmp", "/var/tmp"] {
        if let Ok(dir) = tempfile::Builder::new().prefix("clw-s").tempdir_in(base) {
            return dir;
        }
    }
    tempfile::tempdir().unwrap()
}

struct DaemonFileFixture {
    _temp: tempfile::TempDir,
    state_dir: PathBuf,
    allowed_dir: PathBuf,
    workspace: PathBuf,
    outside: PathBuf,
    account: String,
    environment_id: String,
    instance_id: String,
    session_id: String,
    spy_marker: PathBuf,
    chat: Arc<ChatService>,
    files: FileService,
}

impl DaemonFileFixture {
    fn new() -> Self {
        Self::new_with_temp(tempfile::tempdir().unwrap())
    }

    fn new_with_temp(temp: tempfile::TempDir) -> Self {
        Self::with_workspace(temp, "workspace")
    }

    fn with_workspace(temp: tempfile::TempDir, relative: &str) -> Self {
        let state_dir = temp.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let allowed_dir = temp.path().join("allowed");
        let workspace = allowed_dir.join(relative);
        let outside = temp.path().join("outside");
        let instance_root = temp.path().join("instance-root");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&instance_root).unwrap();

        let workspace = std::fs::canonicalize(&workspace).unwrap();
        let allowed_dir = std::fs::canonicalize(&allowed_dir).unwrap();
        let outside = std::fs::canonicalize(&outside).unwrap();

        // Install a spy binary that writes a marker file if ever launched.
        let spy_marker = temp.path().join("agent_launched.marker");
        let spy_binary = temp.path().join("spy-agent");
        let script = format!(
            "#!/bin/sh\necho launched > '{}'\nexit 99\n",
            spy_marker.display()
        );
        std::fs::write(&spy_binary, script).unwrap();
        std::fs::set_permissions(&spy_binary, std::fs::Permissions::from_mode(0o700)).unwrap();

        let account = current_system_account().unwrap();
        let environment_id = "env_daemon_files".to_owned();
        let instance_id = "opencode-work".to_owned();
        let session_id = "ses_daemon_files_1".to_owned();

        let definitions = vec![InstanceDef {
            id: instance_id.clone(),
            tool: "opencode".to_owned(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: spy_binary,
            root: instance_root,
            allowed_directories: vec![allowed_dir.clone()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(account.clone()),
        }];

        let chat = Arc::new(
            ChatService::new(&environment_id, &account, definitions.clone(), &state_dir).unwrap(),
        );
        seed_daemon_session(
            &state_dir,
            &session_id,
            &environment_id,
            &instance_id,
            workspace.to_str().unwrap(),
        );
        let files = FileService::new(&environment_id, &account, definitions, Arc::clone(&chat));
        Self {
            _temp: temp,
            state_dir,
            allowed_dir,
            workspace,
            outside,
            account,
            environment_id,
            instance_id,
            session_id,
            spy_marker,
            chat,
            files,
        }
    }

    fn read_req(&self, request_id: &str, path: &str, generation: u64) -> FileRequest {
        FileRequest {
            message_type: FILE_REQUEST_TYPE.into(),
            request_id: request_id.into(),
            session_id: self.session_id.clone(),
            environment_id: self.environment_id.clone(),
            instance_id: self.instance_id.clone(),
            expected_system_account: self.account.clone(),
            expected_generation: generation,
            root: self.workspace.to_str().unwrap().to_owned(),
            action: FILE_ACTION_READ.into(),
            path: path.into(),
            max_depth: None,
        }
    }

    fn tree_req(
        &self,
        request_id: &str,
        path: &str,
        depth: Option<usize>,
        generation: u64,
    ) -> FileRequest {
        FileRequest {
            message_type: FILE_REQUEST_TYPE.into(),
            request_id: request_id.into(),
            session_id: self.session_id.clone(),
            environment_id: self.environment_id.clone(),
            instance_id: self.instance_id.clone(),
            expected_system_account: self.account.clone(),
            expected_generation: generation,
            root: self.workspace.to_str().unwrap().to_owned(),
            action: FILE_ACTION_TREE.into(),
            path: path.into(),
            max_depth: depth,
        }
    }
}

fn seed_daemon_session(
    state_dir: &Path,
    session_id: &str,
    environment_id: &str,
    instance_id: &str,
    directory: &str,
) {
    let db_path = state_dir.join("chat.sqlite");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "INSERT INTO chat_sessions
            (clowder_session_id, environment_id, instance_id, native_session_id,
             directory, provider_id, model_id, variant, created_at, updated_at)
         VALUES (?1, ?2, ?3, 'native_do_not_expose', ?4, 'litellm', 'glm--glm-5.4', 'default', 1, 1)",
        params![session_id, environment_id, instance_id, directory],
    )
    .unwrap();
}

#[test]
fn directory_swap_never_returns_outside_content() {
    let fx = DaemonFileFixture::new();
    let real_sub = fx.workspace.join("sub");
    std::fs::create_dir_all(&real_sub).unwrap();
    std::fs::write(real_sub.join("note.txt"), "INSIDE_SAFE_CONTENT").unwrap();
    std::fs::write(fx.outside.join("note.txt"), "OUTSIDE_SECRET_CONTENT").unwrap();

    let pinned_roots = [PinnedAllowedRoot::open(&fx.allowed_dir).unwrap()];
    let cancelled = AtomicBool::new(false);
    let stop = Arc::new(AtomicBool::new(false));
    let swaps = Arc::new(AtomicUsize::new(0));
    let ws = fx.workspace.clone();
    let outside = fx.outside.clone();
    let stop_bg = Arc::clone(&stop);
    let swaps_bg = Arc::clone(&swaps);

    let swapper = std::thread::spawn(move || {
        let sub = ws.join("sub");
        let sub_backup = ws.join("sub_backup");
        let sub_link = ws.join("sub_link");
        while !stop_bg.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(&sub_link);
            let _ = symlink(&outside, &sub_link);
            if std::fs::rename(&sub, &sub_backup).is_ok() {
                let _ = std::fs::rename(&sub_link, &sub);
                swaps_bg.fetch_add(1, Ordering::Relaxed);
                let _ = std::fs::remove_file(&sub);
                let _ = std::fs::rename(&sub_backup, &sub);
            }
        }
    });

    let mut ok_inside = 0usize;
    let mut rejected = 0usize;
    for _ in 0..1500 {
        match safe_read_file_pinned(
            &fx.workspace,
            &pinned_roots,
            "sub/note.txt",
            FILE_READ_MAX_BYTES,
            &cancelled,
        ) {
            Ok(ReadFileOutcome::Text {
                content,
                complete: true,
                ..
            }) => {
                assert_eq!(content, "INSIDE_SAFE_CONTENT");
                assert!(!content.contains("OUTSIDE_SECRET_CONTENT"));
                ok_inside += 1;
            }
            Ok(other) => panic!("unexpected read outcome during swap: {other:?}"),
            Err(
                FileOpError::SymlinkNotAllowed
                | FileOpError::FileNotFound
                | FileOpError::NotADirectory,
            ) => {
                rejected += 1;
            }
            Err(other) => panic!("unexpected error during swap: {other:?}"),
        }
    }
    stop.store(true, Ordering::Relaxed);
    swapper.join().unwrap();

    assert!(
        swaps.load(Ordering::Relaxed) > 0,
        "swapper thread must have executed directory swaps"
    );
    assert!(
        ok_inside + rejected == 1500,
        "all iterations must be accounted for"
    );

    // Also verify replacing the workspace root itself with a symlink to outside is rejected.
    let swapped_root = fx.allowed_dir.join("swapped_ws");
    symlink(&fx.outside, &swapped_root).unwrap();
    assert_eq!(
        safe_read_file_pinned(
            &swapped_root,
            &pinned_roots,
            "note.txt",
            FILE_READ_MAX_BYTES,
            &cancelled,
        ),
        Err(FileOpError::SymlinkNotAllowed)
    );
}

#[tokio::test]
async fn file_request_uses_persisted_session_binding() {
    let fx = DaemonFileFixture::new();
    std::fs::write(fx.workspace.join("ok.txt"), "bound").unwrap();
    let other_ws = fx.allowed_dir.join("other_workspace");
    std::fs::create_dir_all(&other_ws).unwrap();
    std::fs::write(other_ws.join("ok.txt"), "other").unwrap();

    // Matching persisted binding succeeds.
    let ok_resp = fx
        .files
        .handle(fx.read_req("fil_bind_ok_0000000001", "ok.txt", 2), Some(2))
        .await;
    assert!(ok_resp.ok);
    assert_eq!(ok_resp.content.as_deref(), Some("bound"));
    assert!(validate_file_response(&ok_resp));

    // Tampering with root (even to another allowed directory) fails against persisted chat.sqlite.
    let mut bad_root = fx.read_req("fil_bind_root_00000002", "ok.txt", 2);
    bad_root.root = other_ws.to_str().unwrap().to_owned();
    let resp = fx.files.handle(bad_root, Some(2)).await;
    assert!(!resp.ok);
    assert_eq!(resp.error.as_deref(), Some("session_binding_mismatch"));

    // Unknown session fails closed.
    let mut unknown_session = fx.read_req("fil_bind_ses_000000003", "ok.txt", 2);
    unknown_session.session_id = "ses_unknown".into();
    let resp = fx.files.handle(unknown_session, Some(2)).await;
    assert!(!resp.ok);
    assert_eq!(resp.error.as_deref(), Some("session_binding_mismatch"));

    // Wrong environment_id fails closed.
    let mut bad_env = fx.read_req("fil_bind_env_000000004", "ok.txt", 2);
    bad_env.environment_id = "env_wrong".into();
    let resp = fx.files.handle(bad_env, Some(2)).await;
    assert!(!resp.ok);
    assert_eq!(resp.error.as_deref(), Some("environment_mismatch"));

    // Wrong expected_system_account fails closed.
    let mut bad_acct = fx.read_req("fil_bind_acct_00000005", "ok.txt", 2);
    bad_acct.expected_system_account = "wrong_user".into();
    let resp = fx.files.handle(bad_acct, Some(2)).await;
    assert!(!resp.ok);
    assert_eq!(resp.error.as_deref(), Some("execution_account_mismatch"));

    // Persisted session pointing outside allowed_directories is also rejected.
    seed_daemon_session(
        &fx.state_dir,
        "ses_outside",
        &fx.environment_id,
        &fx.instance_id,
        fx.outside.to_str().unwrap(),
    );
    std::fs::write(fx.outside.join("secret.txt"), "nope").unwrap();
    let mut outside_req = fx.read_req("fil_bind_out_000000006", "secret.txt", 2);
    outside_req.session_id = "ses_outside".into();
    outside_req.root = fx.outside.to_str().unwrap().to_owned();
    let resp = fx.files.handle(outside_req, Some(2)).await;
    assert!(!resp.ok);
    assert_eq!(resp.error.as_deref(), Some("invalid_directory"));
}

#[tokio::test]
async fn rejects_non_regular_file() {
    let fx = DaemonFileFixture::new_with_temp(short_socket_tempdir());
    let sub = fx.workspace.join("subdir");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(fx.outside.join("secret.txt"), "outside").unwrap();
    symlink(
        fx.outside.join("secret.txt"),
        fx.workspace.join("escape.txt"),
    )
    .unwrap();
    let _sock = UnixListener::bind(fx.workspace.join("ipc.sock")).unwrap();

    // Directory cannot be read as regular file.
    let dir_resp = fx
        .files
        .handle(fx.read_req("fil_nonreg_dir_0000001", "subdir", 1), Some(1))
        .await;
    assert!(!dir_resp.ok);
    assert_eq!(dir_resp.error.as_deref(), Some("non_regular_file"));

    // Symlink is explicitly rejected.
    let link_resp = fx
        .files
        .handle(
            fx.read_req("fil_nonreg_lnk_0000002", "escape.txt", 1),
            Some(1),
        )
        .await;
    assert!(!link_resp.ok);
    assert_eq!(link_resp.error.as_deref(), Some("symlink_not_allowed"));

    // Unix domain socket is rejected as non_regular_file.
    let sock_resp = fx
        .files
        .handle(
            fx.read_req("fil_nonreg_sck_0000003", "ipc.sock", 1),
            Some(1),
        )
        .await;
    assert!(!sock_resp.ok);
    assert_eq!(sock_resp.error.as_deref(), Some("non_regular_file"));

    // Tree listing does not expose symlinks or sockets as readable nodes.
    let tree = fx
        .files
        .handle(fx.tree_req("fil_nonreg_tre_0000004", "", None, 1), Some(1))
        .await;
    assert!(tree.ok);
    assert!(tree.nodes.iter().all(|n| {
        n.name.as_deref() != Some("escape.txt") && n.name.as_deref() != Some("ipc.sock")
    }));
    // Direct tree request on symlink is rejected.
    let tree_link = fx
        .files
        .handle(
            fx.tree_req("fil_nonreg_tlk_0000005", "escape.txt", None, 1),
            Some(1),
        )
        .await;
    assert!(!tree_link.ok);
    assert_eq!(tree_link.error.as_deref(), Some("symlink_not_allowed"));
}

#[test]
fn rejects_non_regular_file_stays_stable_under_long_tmpdir() {
    // A TMPDIR longer than the 108-byte Unix socket path limit used to make
    // the fixture socket bind fail with SUN_LEN. Re-run the test in a child
    // process whose TMPDIR is deliberately too long for socket bindings.
    let root = tempfile::tempdir().unwrap();
    let long_root = root.path().join("x".repeat(120));
    std::fs::create_dir_all(&long_root).unwrap();
    assert!(long_root.as_os_str().len() > 107);
    run_filtered_self_test(
        &std::env::current_exe().unwrap(),
        "rejects_non_regular_file",
        |cmd| {
            cmd.env("TMPDIR", &long_root);
        },
    );
}

#[tokio::test]
async fn rejects_git_path_and_fifo_without_blocking() {
    let fx = DaemonFileFixture::new();
    std::fs::create_dir_all(fx.workspace.join(".git")).unwrap();
    std::fs::write(fx.workspace.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::create_dir_all(fx.workspace.join("nested/.git")).unwrap();
    std::fs::write(fx.workspace.join("nested/.git/config"), "[core]\n").unwrap();
    std::fs::write(fx.workspace.join("visible.txt"), "ok").unwrap();

    // Create FIFO with no writer.
    let fifo_path = fx.workspace.join("blocking.fifo");
    let c_fifo = std::ffi::CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

    // Direct .git paths are rejected on both read and tree.
    for (idx, git_path) in [".git", ".git/HEAD", "nested/.git", "nested/.git/config"]
        .iter()
        .enumerate()
    {
        let r = fx
            .files
            .handle(
                fx.read_req(&format!("fil_git_read_0000000{idx}"), git_path, 1),
                Some(1),
            )
            .await;
        assert!(!r.ok);
        assert_eq!(r.error.as_deref(), Some("git_path_forbidden"));

        let t = fx
            .files
            .handle(
                fx.tree_req(&format!("fil_git_tree_0000000{idx}"), git_path, None, 1),
                Some(1),
            )
            .await;
        assert!(!t.ok);
        assert_eq!(t.error.as_deref(), Some("git_path_forbidden"));
    }

    // Tree hides .git completely.
    let tree = fx
        .files
        .handle(fx.tree_req("fil_git_hide_000000001", "", None, 1), Some(1))
        .await;
    assert!(tree.ok);
    assert!(tree.nodes.iter().all(|node| {
        node.name.as_deref() != Some(".git")
            && node
                .path
                .as_deref()
                .is_none_or(|p| !p.split('/').any(|c| c == ".git"))
    }));

    // FIFO read and tree return immediately without blocking.
    let start = Instant::now();
    let fifo_read = fx
        .files
        .handle(
            fx.read_req("fil_fifo_read_00000001", "blocking.fifo", 1),
            Some(1),
        )
        .await;
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "FIFO read must not block"
    );
    assert!(!fifo_read.ok);
    assert_eq!(fifo_read.error.as_deref(), Some("non_regular_file"));

    let start = Instant::now();
    let fifo_tree = fx
        .files
        .handle(
            fx.tree_req("fil_fifo_tree_00000002", "blocking.fifo", None, 1),
            Some(1),
        )
        .await;
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "FIFO tree must not block"
    );
    assert!(!fifo_tree.ok);
    assert_eq!(fifo_tree.error.as_deref(), Some("not_a_directory"));
}

#[tokio::test]
async fn invalid_utf8_is_not_lossy() {
    let fx = DaemonFileFixture::new();
    // Invalid UTF-8 file content (no NUL byte).
    std::fs::write(fx.workspace.join("bad_utf8.txt"), b"hello \xff\xfe world").unwrap();
    // Binary file content (contains NUL byte).
    std::fs::write(fx.workspace.join("image.bin"), b"\x89PNG\r\n\x1a\n\x00data").unwrap();
    // Non-UTF-8 filename in directory.
    let bad_name = OsStr::from_bytes(b"bad\xffname.txt");
    std::fs::write(fx.workspace.join(bad_name), b"ignored").unwrap();
    std::fs::write(fx.workspace.join("good.txt"), "hello utf8 ✓\n").unwrap();

    let invalid = fx
        .files
        .handle(
            fx.read_req("fil_utf8_bad_000000001", "bad_utf8.txt", 1),
            Some(1),
        )
        .await;
    assert!(invalid.ok);
    assert_eq!(invalid.content_kind, Some(FileContentKind::InvalidUtf8));
    assert!(!invalid.complete);
    assert!(invalid.content.is_none());
    assert!(invalid.digest.is_none());
    assert!(validate_file_response(&invalid));

    let binary = fx
        .files
        .handle(
            fx.read_req("fil_utf8_bin_000000002", "image.bin", 1),
            Some(1),
        )
        .await;
    assert!(binary.ok);
    assert_eq!(binary.content_kind, Some(FileContentKind::Binary));
    assert!(!binary.complete);
    assert!(binary.content.is_none());
    assert!(binary.digest.is_none());
    assert!(validate_file_response(&binary));

    let good = fx
        .files
        .handle(
            fx.read_req("fil_utf8_good_00000003", "good.txt", 1),
            Some(1),
        )
        .await;
    assert!(good.ok);
    assert_eq!(good.content_kind, Some(FileContentKind::Text));
    assert!(good.complete);
    assert!(!good.truncated);
    assert_eq!(good.content.as_deref(), Some("hello utf8 ✓\n"));
    assert_eq!(
        good.digest.as_deref(),
        Some(sha256_hex("hello utf8 ✓\n".as_bytes()).as_str())
    );
    assert!(is_valid_sha256_hex(good.digest.as_deref().unwrap()));

    // Non-UTF-8 filename is reported as a stable `invalid_utf8` node without lossy decoding.
    let tree = fx
        .files
        .handle(fx.tree_req("fil_utf8_tree_00000004", "", None, 1), Some(1))
        .await;
    assert!(tree.ok);
    assert!(validate_file_response(&tree));
    let bad_node = tree
        .nodes
        .iter()
        .find(|n| n.kind == FileTreeNodeKind::InvalidUtf8)
        .expect("non-UTF-8 filename must produce an invalid_utf8 node");
    assert!(bad_node.name.is_none());
    assert!(bad_node.path.is_none());
    assert!(!bad_node.readable);
    assert_eq!(bad_node.error.as_deref(), Some("invalid_utf8"));
    let serialized = serde_json::to_string(&tree).unwrap();
    assert!(!serialized.contains('\u{fffd}'), "must never emit U+FFFD");

    // Truncated UTF-8 file > 512 KiB (split mid-multi-byte codepoint at 512 KiB boundary).
    let mut oversized = vec![b'a'; FILE_READ_MAX_BYTES - 1];
    oversized.extend_from_slice("你".as_bytes()); // 3-byte UTF-8 char straddling the 512 KiB boundary
    oversized.extend_from_slice(b"tail");
    std::fs::write(fx.workspace.join("large.txt"), &oversized).unwrap();
    let truncated = fx
        .files
        .handle(
            fx.read_req("fil_utf8_trunc_0000005", "large.txt", 1),
            Some(1),
        )
        .await;
    assert!(truncated.ok);
    assert_eq!(truncated.content_kind, Some(FileContentKind::Text));
    assert!(!truncated.complete);
    assert!(truncated.truncated);
    assert_eq!(truncated.truncation_reason.as_deref(), Some("max_bytes"));
    assert!(truncated.digest.is_none());
    assert_eq!(
        truncated.content.as_deref().unwrap().len(),
        FILE_READ_MAX_BYTES - 1
    );
    assert!(validate_file_response(&truncated));
}

#[tokio::test]
async fn serialized_response_limit_is_enforced() {
    let fx = DaemonFileFixture::new();
    std::fs::write(fx.workspace.join("note.txt"), "x".repeat(400)).unwrap();

    // Custom tight serialized limit forces Daemon to reject with compact `response_too_large`.
    let limited_service = FileService::new(
        &fx.environment_id,
        &fx.account,
        vec![InstanceDef {
            id: fx.instance_id.clone(),
            tool: "opencode".into(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: fx.workspace.join("unused"),
            root: fx.workspace.clone(),
            allowed_directories: vec![fx.allowed_dir.clone()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(fx.account.clone()),
        }],
        Arc::clone(&fx.chat),
    )
    .with_max_serialized_bytes(512);

    let resp = limited_service
        .handle(
            fx.read_req("fil_limit_size_0000001", "note.txt", 1),
            Some(1),
        )
        .await;
    assert_eq!(resp.message_type, FILE_RESPONSE_TYPE);
    assert!(!resp.ok);
    assert_eq!(resp.error.as_deref(), Some("response_too_large"));
    assert!(resp.content.is_none());
    assert!(serde_json::to_vec(&resp).unwrap().len() <= 512);
    assert!(validate_file_response(&resp));
}

#[tokio::test]
async fn does_not_launch_agent_for_file_read() {
    let fx = DaemonFileFixture::new();
    std::fs::write(fx.workspace.join("readme.md"), "# Hello\n").unwrap();

    let tree = fx
        .files
        .handle(fx.tree_req("fil_noagent_tr_0000001", "", None, 1), Some(1))
        .await;
    assert!(tree.ok);
    let read = fx
        .files
        .handle(
            fx.read_req("fil_noagent_rd_0000002", "readme.md", 1),
            Some(1),
        )
        .await;
    assert!(read.ok);
    assert_eq!(read.content.as_deref(), Some("# Hello\n"));
    assert!(
        !fx.spy_marker.exists(),
        "file tree/read must never launch the configured Agent binary"
    );
}

#[tokio::test]
async fn expected_generation_mismatch_is_forbidden() {
    let fx = DaemonFileFixture::new();
    std::fs::write(fx.workspace.join("gen.txt"), "gen").unwrap();

    // Missing server generation (legacy Server) -> rejected.
    let no_gen = fx
        .files
        .handle(fx.read_req("fil_gen_none_000000001", "gen.txt", 3), None)
        .await;
    assert!(!no_gen.ok);
    assert_eq!(no_gen.error.as_deref(), Some("generation_mismatch"));

    // Stale expected_generation -> rejected.
    let stale = fx
        .files
        .handle(fx.read_req("fil_gen_stale_00000002", "gen.txt", 2), Some(3))
        .await;
    assert!(!stale.ok);
    assert_eq!(stale.error.as_deref(), Some("generation_mismatch"));

    // Future expected_generation -> rejected.
    let future = fx
        .files
        .handle(fx.read_req("fil_gen_future_0000003", "gen.txt", 4), Some(3))
        .await;
    assert!(!future.ok);
    assert_eq!(future.error.as_deref(), Some("generation_mismatch"));

    // Exact match succeeds.
    let exact = fx
        .files
        .handle(fx.read_req("fil_gen_exact_00000004", "gen.txt", 3), Some(3))
        .await;
    assert!(exact.ok);
    assert_eq!(exact.connection_generation, 3);
}

#[tokio::test]
async fn repeated_tree_requests_list_files_at_the_allowed_root() {
    let fx = DaemonFileFixture::with_workspace(tempfile::tempdir().unwrap(), "");
    std::fs::write(fx.workspace.join("sample.txt"), "sample").unwrap();

    for i in 1..=3 {
        let req = fx.tree_req(&format!("fil_repeat_root_{i:08}"), "", None, 1);
        let tree = fx.files.handle(req, Some(1)).await;
        assert!(tree.ok && tree.complete && validate_file_response(&tree));
        assert_eq!(tree.nodes.len(), 1, "request {i}");
        assert_eq!(tree.nodes[0].path.as_deref(), Some("sample.txt"));
        assert_eq!(tree.nodes[0].kind, FileTreeNodeKind::File);
        assert!(tree.nodes[0].readable);
    }
}

#[tokio::test]
async fn concurrent_tree_requests_list_the_allowed_root_and_subdirectory_independently() {
    let fx = DaemonFileFixture::with_workspace(tempfile::tempdir().unwrap(), "");
    let sub = fx.workspace.join("sub");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join("nested.txt"), "nested").unwrap();

    let list = |id, path| fx.files.handle(fx.tree_req(id, path, None, 1), Some(1));
    let (first, nested, second) = tokio::join!(
        list("fil_concurrent_root_a", ""),
        list("fil_concurrent_subdir", "sub"),
        list("fil_concurrent_root_b", ""),
    );
    for tree in [first, second] {
        assert!(tree.ok && tree.complete && validate_file_response(&tree));
        assert_eq!(tree.nodes.len(), 2);
        assert_eq!(tree.nodes[0].path.as_deref(), Some("sub"));
        assert_eq!(tree.nodes[1].path.as_deref(), Some("sub/nested.txt"));
    }
    assert!(nested.ok && nested.complete && validate_file_response(&nested));
    assert_eq!(nested.nodes.len(), 1);
    assert_eq!(nested.nodes[0].path.as_deref(), Some("sub/nested.txt"));
}

#[tokio::test]
async fn tree_enforces_hard_depth_and_node_limits_and_permission_errors() {
    if run_unprivileged_if_root("tree_enforces_hard_depth_and_node_limits_and_permission_errors") {
        return;
    }
    let fx = DaemonFileFixture::new();
    // Create a 10-level nested directory to exercise FILE_TREE_MAX_DEPTH (8).
    let mut deep = fx.workspace.clone();
    for level in 1..=10 {
        deep = deep.join(format!("d{level}"));
    }
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(deep.join("leaf.txt"), "deep").unwrap();

    let depth_tree = fx
        .files
        .handle(fx.tree_req("fil_depth_cap_00000001", "", None, 1), Some(1))
        .await;
    assert!(depth_tree.ok);
    assert!(!depth_tree.complete);
    assert!(depth_tree.truncated);
    assert_eq!(depth_tree.truncation_reason.as_deref(), Some("max_depth"));
    assert!(
        depth_tree
            .nodes
            .iter()
            .all(|n| n.depth <= FILE_TREE_MAX_DEPTH)
    );
    let d8 = depth_tree
        .nodes
        .iter()
        .find(|n| n.name.as_deref() == Some("d8"))
        .expect("d8 node at max depth");
    assert!(d8.truncated);
    assert!(validate_file_response(&depth_tree));

    // Create 1010 files to exercise FILE_TREE_MAX_NODES (1000).
    let many_dir = fx.workspace.join("many");
    std::fs::create_dir_all(&many_dir).unwrap();
    for idx in 0..1010 {
        std::fs::write(many_dir.join(format!("f_{idx:04}.txt")), "x").unwrap();
    }
    let nodes_tree = fx
        .files
        .handle(
            fx.tree_req("fil_nodes_cap_00000002", "many", None, 1),
            Some(1),
        )
        .await;
    assert!(nodes_tree.ok);
    assert!(!nodes_tree.complete);
    assert!(nodes_tree.truncated);
    assert_eq!(nodes_tree.truncation_reason.as_deref(), Some("max_nodes"));
    assert_eq!(nodes_tree.nodes.len(), FILE_TREE_MAX_NODES);
    assert!(validate_file_response(&nodes_tree));

    // Unreadable file returns `permission_denied` (root runs this test as an
    // unprivileged child so DAC checks are enforced instead of skipped).
    let locked = fx.workspace.join("locked.txt");
    std::fs::write(&locked, "secret").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let denied = fx
        .files
        .handle(
            fx.read_req("fil_perm_deny_00000003", "locked.txt", 1),
            Some(1),
        )
        .await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!denied.ok);
    assert_eq!(denied.error.as_deref(), Some("permission_denied"));
}

#[tokio::test]
async fn ancestor_real_directory_swap_is_rejected_and_never_reads_outside() {
    let fx = DaemonFileFixture::new();
    std::fs::write(fx.workspace.join("note.txt"), "AUTHORIZED_INSIDE").unwrap();

    // Create a second REAL directory (NOT a symlink) with the same relative workspace/note.txt.
    let rogue_allowed = fx.allowed_dir.parent().unwrap().join("rogue_allowed");
    let rogue_workspace = rogue_allowed.join("workspace");
    std::fs::create_dir_all(&rogue_workspace).unwrap();
    std::fs::write(rogue_workspace.join("note.txt"), "ROGUE_OUTSIDE_SECRET").unwrap();

    // Sanity check: before swap, pinned allow-root succeeds and reads authorized content.
    let before = fx
        .files
        .handle(
            fx.read_req("fil_anc_before_0000001", "note.txt", 1),
            Some(1),
        )
        .await;
    assert!(before.ok);
    assert_eq!(before.content.as_deref(), Some("AUTHORIZED_INSIDE"));

    // Part A: Deterministic non-symlink real ancestor replacement.
    let backup_allowed = fx.allowed_dir.parent().unwrap().join("allowed_backup");
    std::fs::rename(&fx.allowed_dir, &backup_allowed).unwrap();
    std::fs::rename(&rogue_allowed, &fx.allowed_dir).unwrap();

    let swapped_read = fx
        .files
        .handle(
            fx.read_req("fil_anc_swap_000000002", "note.txt", 1),
            Some(1),
        )
        .await;
    assert!(!swapped_read.ok);
    assert_eq!(swapped_read.error.as_deref(), Some("invalid_directory"));
    assert!(swapped_read.content.is_none());

    let swapped_tree = fx
        .files
        .handle(fx.tree_req("fil_anc_tree_000000003", "", None, 1), Some(1))
        .await;
    assert!(!swapped_tree.ok);
    assert_eq!(swapped_tree.error.as_deref(), Some("invalid_directory"));
    assert!(swapped_tree.nodes.is_empty());

    // Restore original allow-root and verify reads work again.
    std::fs::rename(&fx.allowed_dir, &rogue_allowed).unwrap();
    std::fs::rename(&backup_allowed, &fx.allowed_dir).unwrap();
    let restored = fx
        .files
        .handle(
            fx.read_req("fil_anc_restor_0000004", "note.txt", 1),
            Some(1),
        )
        .await;
    assert!(restored.ok);
    assert_eq!(restored.content.as_deref(), Some("AUTHORIZED_INSIDE"));

    // Part B: Concurrent real ancestor swap race (no symlinks involved).
    let stop = Arc::new(AtomicBool::new(false));
    let swaps = Arc::new(AtomicUsize::new(0));
    let allowed_bg = fx.allowed_dir.clone();
    let rogue_bg = rogue_allowed.clone();
    let backup_bg = backup_allowed.clone();
    let stop_bg = Arc::clone(&stop);
    let swaps_bg = Arc::clone(&swaps);

    let swapper = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            if std::fs::rename(&allowed_bg, &backup_bg).is_ok() {
                if std::fs::rename(&rogue_bg, &allowed_bg).is_ok() {
                    swaps_bg.fetch_add(1, Ordering::Relaxed);
                    let _ = std::fs::rename(&allowed_bg, &rogue_bg);
                }
                let _ = std::fs::rename(&backup_bg, &allowed_bg);
            }
        }
    });

    for idx in 0..400 {
        let resp = fx
            .files
            .handle(
                fx.read_req(&format!("fil_anc_race_{idx:08}"), "note.txt", 1),
                Some(1),
            )
            .await;
        if resp.ok {
            assert_eq!(
                resp.content.as_deref(),
                Some("AUTHORIZED_INSIDE"),
                "must never read content from swapped real ancestor directory"
            );
        } else {
            assert!(
                matches!(
                    resp.error.as_deref(),
                    Some("invalid_directory" | "file_not_found")
                ),
                "unexpected error during real ancestor swap: {:?}",
                resp.error
            );
        }
    }
    stop.store(true, Ordering::Relaxed);
    swapper.join().unwrap();
    assert!(
        swaps.load(Ordering::Relaxed) > 0,
        "swapper thread must have executed real ancestor directory swaps"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_retains_session_and_global_permits_until_worker_exits() {
    let fx = DaemonFileFixture::new();
    std::fs::write(fx.workspace.join("slow.txt"), "finished_ok").unwrap();
    seed_daemon_session(
        &fx.state_dir,
        "ses_daemon_files_2",
        &fx.environment_id,
        &fx.instance_id,
        fx.workspace.to_str().unwrap(),
    );
    seed_daemon_session(
        &fx.state_dir,
        "ses_daemon_files_3",
        &fx.environment_id,
        &fx.instance_id,
        fx.workspace.to_str().unwrap(),
    );

    #[derive(Default)]
    struct GateState {
        entered: usize,
        exited: usize,
        observed_cancelled: usize,
        release: bool,
    }
    let gate = Arc::new((Mutex::new(GateState::default()), Condvar::new()));
    let state_changed = Arc::new(tokio::sync::Notify::new());
    let hook_gate = Arc::clone(&gate);
    let hook_notify = Arc::clone(&state_changed);
    let hook: BlockingWorkHook = Arc::new(move |_path, cancelled| {
        let (lock, cvar) = &*hook_gate;
        let mut guard = lock.lock().unwrap();
        guard.entered += 1;
        cvar.notify_all();
        hook_notify.notify_waiters();
        while !guard.release {
            guard = cvar.wait(guard).unwrap();
        }
        if cancelled.load(Ordering::Acquire) {
            guard.observed_cancelled += 1;
        }
        guard.exited += 1;
        cvar.notify_all();
        hook_notify.notify_waiters();
    });

    let service = Arc::new(
        FileService::new(
            &fx.environment_id,
            &fx.account,
            vec![InstanceDef {
                id: fx.instance_id.clone(),
                tool: "opencode".into(),
                args: Vec::new(),
                env_allowlist: Vec::new(),
                config_sources: Vec::new(),
                binary: fx.workspace.join("unused"),
                root: fx.workspace.clone(),
                allowed_directories: vec![fx.allowed_dir.clone()],
                allowed_git_metadata_roots: Vec::new(),
                system_account: Some(fx.account.clone()),
            }],
            Arc::clone(&fx.chat),
        )
        .with_timeout(Duration::from_millis(40))
        .with_concurrency_limits(4, 6)
        .with_work_hook(hook),
    );

    let wait_entered = |target: usize| {
        let gate = Arc::clone(&gate);
        let notify = Arc::clone(&state_changed);
        async move {
            loop {
                let notified = notify.notified();
                if gate.0.lock().unwrap().entered >= target {
                    return;
                }
                notified.await;
            }
        }
    };

    // 1. Fill all 4 per-session slots for session 1 and let them time out while blocked.
    let mut s1_handles = Vec::new();
    for idx in 0..4 {
        let svc = Arc::clone(&service);
        let req = fx.read_req(&format!("fil_to_s1_{idx:012}"), "slow.txt", 1);
        s1_handles.push(tokio::spawn(async move { svc.handle(req, Some(1)).await }));
    }
    wait_entered(4).await;
    for handle in s1_handles {
        let resp = handle.await.unwrap();
        assert!(!resp.ok);
        assert_eq!(resp.error.as_deref(), Some("timeout"));
    }

    // Permits MUST still be held while the 4 timed-out blocking workers have not exited.
    assert_eq!(service.active_worker_counts(&fx.session_id), (4, 4));
    let fifth = service
        .handle(
            fx.read_req("fil_to_s1_fifth_000001", "slow.txt", 1),
            Some(1),
        )
        .await;
    assert!(!fifth.ok);
    assert_eq!(fifth.error.as_deref(), Some("concurrency_limit_exceeded"));
    assert_eq!(gate.0.lock().unwrap().entered, 4);

    // 2. Fill remaining 2 global slots using session 2 (total global = 6).
    let mut s2_handles = Vec::new();
    for idx in 0..2 {
        let svc = Arc::clone(&service);
        let mut req = fx.read_req(&format!("fil_to_s2_{idx:012}"), "slow.txt", 1);
        req.session_id = "ses_daemon_files_2".into();
        s2_handles.push(tokio::spawn(async move { svc.handle(req, Some(1)).await }));
    }
    wait_entered(6).await;
    for handle in s2_handles {
        let resp = handle.await.unwrap();
        assert!(!resp.ok);
        assert_eq!(resp.error.as_deref(), Some("timeout"));
    }
    assert_eq!(service.active_worker_counts("ses_daemon_files_2"), (2, 6));

    // Session 3 has 0 active requests of its own, yet must be rejected by the global cap (6).
    let mut s3_req = fx.read_req("fil_to_s3_global_00001", "slow.txt", 1);
    s3_req.session_id = "ses_daemon_files_3".into();
    let global_denied = service.handle(s3_req, Some(1)).await;
    assert!(!global_denied.ok);
    assert_eq!(
        global_denied.error.as_deref(),
        Some("concurrency_limit_exceeded")
    );
    assert_eq!(gate.0.lock().unwrap().entered, 6);

    // 3. Release all 6 blocked workers and verify they observed cancellation and release permits.
    {
        let (lock, cvar) = &*gate;
        let mut guard = lock.lock().unwrap();
        guard.release = true;
        cvar.notify_all();
    }
    loop {
        let notified = state_changed.notified();
        {
            let guard = gate.0.lock().unwrap();
            if guard.exited >= 6 {
                assert_eq!(guard.observed_cancelled, 6);
                break;
            }
        }
        notified.await;
    }

    // Wait briefly for the closure frames to drop their `FileWorkPermit` right after `exited` increments.
    let deadline = Instant::now() + Duration::from_secs(2);
    while service.active_worker_counts(&fx.session_id) != (0, 0) {
        assert!(
            Instant::now() < deadline,
            "permits were not released after blocking workers exited"
        );
        tokio::task::yield_now().await;
    }

    // 4. After workers exit, slots are cleanly freed and a normal file read succeeds.
    let ok = service
        .handle(
            fx.read_req("fil_to_s1_after_000001", "slow.txt", 1),
            Some(1),
        )
        .await;
    assert!(ok.ok);
    assert_eq!(ok.content.as_deref(), Some("finished_ok"));
    assert_eq!(service.active_worker_counts(&fx.session_id), (0, 0));
}

#[tokio::test]
async fn tree_reports_unreadable_files_and_does_not_drop_fstatat_errors() {
    if run_unprivileged_if_root("tree_reports_unreadable_files_and_does_not_drop_fstatat_errors") {
        return;
    }
    let fx = DaemonFileFixture::new();
    std::fs::write(fx.workspace.join("readable.txt"), "ok").unwrap();
    let locked_file = fx.workspace.join("locked.txt");
    std::fs::write(&locked_file, "secret").unwrap();
    std::fs::set_permissions(&locked_file, std::fs::Permissions::from_mode(0o000)).unwrap();

    // `0o444` directory (read without execute/search): `readdir` succeeds, then `fstatat` fails EACCES!
    let no_exec_dir = fx.workspace.join("no_exec_dir");
    std::fs::create_dir_all(&no_exec_dir).unwrap();
    std::fs::write(no_exec_dir.join("inside.txt"), "hidden").unwrap();
    std::fs::set_permissions(&no_exec_dir, std::fs::Permissions::from_mode(0o444)).unwrap();

    // `0o000` directory: `openat` fails EACCES.
    let no_read_dir = fx.workspace.join("no_read_dir");
    std::fs::create_dir_all(&no_read_dir).unwrap();
    std::fs::write(no_read_dir.join("inside.txt"), "hidden").unwrap();
    std::fs::set_permissions(&no_read_dir, std::fs::Permissions::from_mode(0o000)).unwrap();

    let tree = fx
        .files
        .handle(fx.tree_req("fil_perm_tree_00000001", "", None, 1), Some(1))
        .await;
    let direct_no_exec = fx
        .files
        .handle(
            fx.tree_req("fil_perm_noex_00000002", "no_exec_dir", None, 1),
            Some(1),
        )
        .await;

    // Restore permissions before asserting so TempDir always cleans up even on assertion failure.
    std::fs::set_permissions(&locked_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::set_permissions(&no_exec_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&no_read_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Root tree succeeds with incomplete flag (unreadable subtrees exist) and valid protocol shape.
    assert!(tree.ok);
    assert!(
        !tree.complete,
        "tree with unreadable subtrees must never be marked complete"
    );
    assert!(validate_file_response(&tree));

    let readable_node = tree
        .nodes
        .iter()
        .find(|n| n.name.as_deref() == Some("readable.txt"))
        .expect("readable.txt node");
    assert!(readable_node.readable);
    assert!(readable_node.error.is_none());

    // SUGGESTION-1: mode 000 regular file reports `readable: false` + `permission_denied`.
    let locked_node = tree
        .nodes
        .iter()
        .find(|n| n.name.as_deref() == Some("locked.txt"))
        .expect("locked.txt node");
    assert!(!locked_node.readable);
    assert_eq!(locked_node.error.as_deref(), Some("permission_denied"));

    // SUGGESTION-2: `0444` no-exec dir where `fstatat` failed EACCES is marked unreadable, not silently empty/complete.
    let no_exec_node = tree
        .nodes
        .iter()
        .find(|n| n.name.as_deref() == Some("no_exec_dir"))
        .expect("no_exec_dir node");
    assert!(!no_exec_node.readable);
    assert_eq!(no_exec_node.error.as_deref(), Some("permission_denied"));

    let no_read_node = tree
        .nodes
        .iter()
        .find(|n| n.name.as_deref() == Some("no_read_dir"))
        .expect("no_read_dir node");
    assert!(!no_read_node.readable);
    assert_eq!(no_read_node.error.as_deref(), Some("permission_denied"));

    // Direct tree request on `0444` no-exec directory fails with `permission_denied` (never drops fstatat error).
    assert!(!direct_no_exec.ok);
    assert!(!direct_no_exec.complete);
    assert_eq!(direct_no_exec.error.as_deref(), Some("permission_denied"));
}
