//! Daemon-side safe read-only Git status/diff integration and V03 security tests (ADR-0023).

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use clowder_daemon::chat::ChatService;
use clowder_daemon::files::FileService;
use clowder_daemon::git::GitService;
use clowder_daemon::targets::{InstanceDef, current_system_account};
use clowder_protocol::{
    FILE_ACTION_READ, FILE_REQUEST_TYPE, FileRequest, GIT_ACTION_DIFF, GIT_ACTION_STATUS,
    GIT_REQUEST_TYPE, GIT_RESPONSE_TYPE, GitChangeKind, GitContentKind, GitDiffScope, GitRequest,
    is_valid_sha256_hex, validate_git_response,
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

fn run_git_setup(dir: &Path, args: &[&str]) {
    assert!(
        dir.is_absolute(),
        "test git setup must use an absolute temp path: {}",
        dir.display()
    );
    // Clear inherited environment (especially GIT_DIR/GIT_WORK_TREE/GIT_INDEX_FILE/
    // GIT_OBJECT_DIRECTORY/GIT_COMMON_DIR/GIT_PREFIX/GIT_CONFIG_* set by git hooks
    // like pre-push) so temporary test repos can never touch the host repository.
    let output = Command::new("/usr/bin/git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_DISCOVERY_ACROSS_FILESYSTEM", "0")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git setup");
    assert!(
        output.status.success(),
        "git {:?} in {} failed: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn chmod_recursive_write(path: &Path, writable: bool) {
    fn walk(p: &Path, writable: bool, dirs_after: &mut Vec<PathBuf>) {
        let Ok(meta) = std::fs::symlink_metadata(p) else {
            return;
        };
        if meta.file_type().is_symlink() {
            return;
        }
        if meta.is_dir() {
            if writable {
                let mode = meta.permissions().mode() | 0o200;
                let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode));
            }
            if let Ok(entries) = std::fs::read_dir(p) {
                for entry in entries.flatten() {
                    walk(&entry.path(), writable, dirs_after);
                }
            }
            if !writable {
                dirs_after.push(p.to_path_buf());
            }
        } else {
            let mode = if writable {
                meta.permissions().mode() | 0o200
            } else {
                meta.permissions().mode() & !0o222
            };
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode));
        }
    }
    let mut dirs_after = Vec::new();
    walk(path, writable, &mut dirs_after);
    for dir in dirs_after {
        if let Ok(meta) = std::fs::symlink_metadata(&dir) {
            let mode = meta.permissions().mode() & !0o222;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode));
        }
    }
}

struct ReadOnlyGuard(PathBuf);

impl Drop for ReadOnlyGuard {
    fn drop(&mut self) {
        chmod_recursive_write(&self.0, true);
    }
}

struct DaemonGitFixture {
    _temp: tempfile::TempDir,
    allowed_dir: PathBuf,
    metadata_only_dir: PathBuf,
    workspace: PathBuf,
    outside: PathBuf,
    account: String,
    environment_id: String,
    instance_id: String,
    session_id: String,
    spy_marker: PathBuf,
    chat: Arc<ChatService>,
    definitions: Vec<InstanceDef>,
    git: GitService,
    files: FileService,
}

impl DaemonGitFixture {
    fn new() -> Self {
        Self::with_workspace_rel("workspace", false)
    }

    fn with_workspace_rel(rel: &str, enable_extra_metadata_root: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let allowed_dir = temp.path().join("allowed");
        let metadata_only_dir = temp.path().join("meta-only");
        let workspace = allowed_dir.join(rel);
        let outside = temp.path().join("outside");
        let instance_root = temp.path().join("instance-root");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&metadata_only_dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&instance_root).unwrap();

        let workspace = std::fs::canonicalize(&workspace).unwrap();
        let allowed_dir = std::fs::canonicalize(&allowed_dir).unwrap();
        let metadata_only_dir = std::fs::canonicalize(&metadata_only_dir).unwrap();
        let outside = std::fs::canonicalize(&outside).unwrap();

        // Spy agent binary: must NEVER be executed by any Git request.
        let spy_marker = temp.path().join("agent_launched.marker");
        let spy_binary = temp.path().join("spy-agent");
        let script = format!(
            "#!/bin/sh\necho launched > '{}'\nexit 99\n",
            spy_marker.display()
        );
        std::fs::write(&spy_binary, script).unwrap();
        std::fs::set_permissions(&spy_binary, std::fs::Permissions::from_mode(0o700)).unwrap();

        let account = current_system_account().unwrap();
        let environment_id = "env_daemon_git".to_owned();
        let instance_id = "opencode-work".to_owned();
        let session_id = "ses_daemon_git_1".to_owned();

        let definitions = vec![InstanceDef {
            id: instance_id.clone(),
            tool: "opencode".to_owned(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: spy_binary,
            root: instance_root,
            allowed_directories: vec![allowed_dir.clone()],
            allowed_git_metadata_roots: if enable_extra_metadata_root {
                vec![metadata_only_dir.clone()]
            } else {
                Vec::new()
            },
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
        let git = GitService::new(
            &environment_id,
            &account,
            definitions.clone(),
            Arc::clone(&chat),
        );
        let files = FileService::new(
            &environment_id,
            &account,
            definitions.clone(),
            Arc::clone(&chat),
        );
        Self {
            _temp: temp,
            allowed_dir,
            metadata_only_dir,
            workspace,
            outside,
            account,
            environment_id,
            instance_id,
            session_id,
            spy_marker,
            chat,
            definitions,
            git,
            files,
        }
    }

    fn status_req(&self, request_id: &str, generation: u64) -> GitRequest {
        GitRequest {
            message_type: GIT_REQUEST_TYPE.into(),
            request_id: request_id.into(),
            session_id: self.session_id.clone(),
            environment_id: self.environment_id.clone(),
            instance_id: self.instance_id.clone(),
            expected_system_account: self.account.clone(),
            expected_generation: generation,
            root: self.workspace.to_str().unwrap().to_owned(),
            action: GIT_ACTION_STATUS.into(),
            path: String::new(),
            scope: None,
        }
    }

    fn diff_req(
        &self,
        request_id: &str,
        scope: GitDiffScope,
        path: &str,
        generation: u64,
    ) -> GitRequest {
        GitRequest {
            message_type: GIT_REQUEST_TYPE.into(),
            request_id: request_id.into(),
            session_id: self.session_id.clone(),
            environment_id: self.environment_id.clone(),
            instance_id: self.instance_id.clone(),
            expected_system_account: self.account.clone(),
            expected_generation: generation,
            root: self.workspace.to_str().unwrap().to_owned(),
            action: GIT_ACTION_DIFF.into(),
            path: path.into(),
            scope: Some(scope),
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

fn find_lock_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, found);
                } else if path.extension().and_then(|e| e.to_str()) == Some("lock") {
                    found.push(path);
                }
            }
        }
    }
    walk(root, &mut found);
    found
}

#[tokio::test]
async fn git_worktree_metadata_inside_allowed_root_is_read_only() {
    // 1. Linked worktree with metadata inside `allowed_git_metadata_roots`
    // (separate from `allowed_directories`) must work read-only while FileService
    // still refuses to access `metadata_only_dir`.
    let fx = DaemonGitFixture::with_workspace_rel("wt-1", true);
    let main_repo = fx.metadata_only_dir.join("main-repo");
    std::fs::create_dir_all(&main_repo).unwrap();
    run_git_setup(&main_repo, &["init", "-b", "main"]);
    std::fs::write(main_repo.join("a.txt"), "hello\n").unwrap();
    std::fs::write(main_repo.join("keep.txt"), "keep\n").unwrap();
    run_git_setup(&main_repo, &["add", "a.txt", "keep.txt"]);
    run_git_setup(&main_repo, &["commit", "-m", "initial"]);

    // Remove empty placeholder dir so `git worktree add` creates the linked worktree there.
    std::fs::remove_dir(&fx.workspace).unwrap();
    run_git_setup(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "wt-branch",
            fx.workspace.to_str().unwrap(),
            "HEAD",
        ],
    );

    std::fs::write(fx.workspace.join("a.txt"), "hello\nstaged-change\n").unwrap();
    run_git_setup(&fx.workspace, &["add", "a.txt"]);
    std::fs::write(
        fx.workspace.join("a.txt"),
        "hello\nstaged-change\nunstaged-change\n",
    )
    .unwrap();
    std::fs::write(fx.workspace.join("untracked.txt"), "new file\n").unwrap();

    // Freeze ALL git metadata strictly read-only (`a-w`) to prove zero writes / zero locks.
    let main_dot_git = main_repo.join(".git");
    chmod_recursive_write(&main_dot_git, false);
    let _guard = ReadOnlyGuard(main_dot_git.clone());

    let status = fx
        .git
        .handle(fx.status_req("git_wt_ro_status_0001", 2), Some(2))
        .await;
    assert!(validate_git_response(&status), "status={status:?}");
    assert!(status.ok);
    assert_eq!(status.message_type, GIT_RESPONSE_TYPE);
    assert!(status.complete);
    assert!(!status.truncated);
    let repo = status.repo.as_ref().unwrap();
    assert!(repo.is_worktree);
    assert_eq!(repo.branch.as_deref(), Some("wt-branch"));
    assert!(!repo.unborn);
    assert!(!repo.clean);
    assert!(status.status_entries.iter().any(|e| {
        e.path.as_deref() == Some("a.txt")
            && e.staged == GitChangeKind::Modified
            && e.unstaged == GitChangeKind::Modified
    }));
    assert!(status.status_entries.iter().any(|e| {
        e.path.as_deref() == Some("untracked.txt")
            && e.untracked
            && e.staged == GitChangeKind::Unmodified
            && e.unstaged == GitChangeKind::Untracked
    }));

    let staged_diff = fx
        .git
        .handle(
            fx.diff_req("git_wt_ro_staged_0001", GitDiffScope::Staged, "a.txt", 2),
            Some(2),
        )
        .await;
    assert!(validate_git_response(&staged_diff));
    assert!(staged_diff.ok);
    assert!(staged_diff.complete);
    assert_eq!(staged_diff.baseline.as_deref(), Some("head_to_index"));
    let staged_text = staged_diff.content.as_deref().unwrap();
    assert!(staged_text.contains("+staged-change"));
    assert!(!staged_text.contains("+unstaged-change"));
    assert_eq!(
        staged_diff.digest.as_deref(),
        Some(sha256_hex(staged_text.as_bytes()).as_str())
    );

    let unstaged_diff = fx
        .git
        .handle(
            fx.diff_req("git_wt_ro_unstaged_001", GitDiffScope::Unstaged, "a.txt", 2),
            Some(2),
        )
        .await;
    assert!(validate_git_response(&unstaged_diff));
    assert!(unstaged_diff.ok);
    assert!(unstaged_diff.complete);
    assert_eq!(unstaged_diff.baseline.as_deref(), Some("index_to_worktree"));
    let unstaged_text = unstaged_diff.content.as_deref().unwrap();
    assert!(unstaged_text.contains("+unstaged-change"));
    assert_eq!(
        unstaged_diff.digest.as_deref(),
        Some(sha256_hex(unstaged_text.as_bytes()).as_str())
    );

    // Zero lock files left behind and Agent never launched.
    assert!(find_lock_files(&main_dot_git).is_empty());
    assert!(!fx.spy_marker.exists());

    // Least-privilege check: `allowed_git_metadata_roots` does NOT grant FileService access
    // to read `.git` or anything inside `metadata_only_dir`.
    let file_git_req = FileRequest {
        message_type: FILE_REQUEST_TYPE.into(),
        request_id: "fil_wt_meta_forbid_01".into(),
        session_id: fx.session_id.clone(),
        environment_id: fx.environment_id.clone(),
        instance_id: fx.instance_id.clone(),
        expected_system_account: fx.account.clone(),
        expected_generation: 2,
        root: fx.workspace.to_str().unwrap().to_owned(),
        action: FILE_ACTION_READ.into(),
        path: ".git".into(),
        max_depth: None,
    };
    let file_resp = fx.files.handle(file_git_req, Some(2)).await;
    assert!(!file_resp.ok);
    assert_eq!(file_resp.error.as_deref(), Some("git_path_forbidden"));
}

#[tokio::test]
async fn git_metadata_outside_root_is_rejected() {
    // 1. Linked worktree pointing to a main repo OUTSIDE allowed roots.
    {
        let fx = DaemonGitFixture::new();
        let outside_repo = fx.outside.join("outside-repo");
        std::fs::create_dir_all(&outside_repo).unwrap();
        run_git_setup(&outside_repo, &["init", "-b", "main"]);
        std::fs::write(outside_repo.join("secret.txt"), "secret\n").unwrap();
        run_git_setup(&outside_repo, &["add", "secret.txt"]);
        run_git_setup(&outside_repo, &["commit", "-m", "init"]);

        std::fs::remove_dir(&fx.workspace).unwrap();
        run_git_setup(
            &outside_repo,
            &[
                "worktree",
                "add",
                "-b",
                "escape-wt",
                fx.workspace.to_str().unwrap(),
                "HEAD",
            ],
        );

        let resp = fx
            .git
            .handle(fx.status_req("git_outside_wt_000001", 1), Some(1))
            .await;
        assert!(validate_git_response(&resp));
        assert!(!resp.ok);
        assert_eq!(resp.error.as_deref(), Some("git_metadata_outside_root"));
    }

    // 2. Forged worktree where `gitdir/gitdir` back-pointer points to a DIFFERENT workspace.
    {
        let fx = DaemonGitFixture::new();
        let main_repo = fx.allowed_dir.join("main-repo");
        let other_wt = fx.allowed_dir.join("other-wt");
        std::fs::create_dir_all(&main_repo).unwrap();
        run_git_setup(&main_repo, &["init", "-b", "main"]);
        std::fs::write(main_repo.join("a.txt"), "ok\n").unwrap();
        run_git_setup(&main_repo, &["add", "a.txt"]);
        run_git_setup(&main_repo, &["commit", "-m", "init"]);
        run_git_setup(
            &main_repo,
            &[
                "worktree",
                "add",
                "-b",
                "other",
                other_wt.to_str().unwrap(),
                "HEAD",
            ],
        );
        // Point `fx.workspace/.git` at `other-wt`'s gitdir, whose back-pointer still points to `other-wt/.git`.
        let other_git_content = std::fs::read_to_string(other_wt.join(".git")).unwrap();
        std::fs::write(fx.workspace.join(".git"), other_git_content).unwrap();

        let resp = fx
            .git
            .handle(fx.status_req("git_forged_backptr_01", 1), Some(1))
            .await;
        assert!(validate_git_response(&resp));
        assert!(!resp.ok);
        assert_eq!(resp.error.as_deref(), Some("git_metadata_outside_root"));
    }

    // 3. Forged worktree where `gitdir` is NOT under `commondir/worktrees/<name>`.
    {
        let fx = DaemonGitFixture::new();
        let main_repo = fx.allowed_dir.join("main-repo");
        std::fs::create_dir_all(&main_repo).unwrap();
        run_git_setup(&main_repo, &["init", "-b", "main"]);
        std::fs::write(main_repo.join("a.txt"), "ok\n").unwrap();
        run_git_setup(&main_repo, &["add", "a.txt"]);
        run_git_setup(&main_repo, &["commit", "-m", "init"]);
        let fake_gitdir = fx.allowed_dir.join("fake-gitdir");
        std::fs::create_dir_all(&fake_gitdir).unwrap();
        std::fs::write(fake_gitdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            fake_gitdir.join("commondir"),
            format!("{}\n", main_repo.join(".git").display()),
        )
        .unwrap();
        std::fs::write(
            fake_gitdir.join("gitdir"),
            format!("{}\n", fx.workspace.join(".git").display()),
        )
        .unwrap();
        std::fs::write(
            fx.workspace.join(".git"),
            format!("gitdir: {}\n", fake_gitdir.display()),
        )
        .unwrap();

        let resp = fx
            .git
            .handle(fx.status_req("git_fake_gitdir_00001", 1), Some(1))
            .await;
        assert!(validate_git_response(&resp));
        assert!(!resp.ok);
        assert_eq!(resp.error.as_deref(), Some("git_metadata_outside_root"));
    }

    // 4. Symlink `.git` pointing to another repo is rejected.
    {
        let fx = DaemonGitFixture::new();
        let outside_repo = fx.outside.join("sym-target");
        std::fs::create_dir_all(&outside_repo).unwrap();
        run_git_setup(&outside_repo, &["init", "-b", "main"]);
        symlink(outside_repo.join(".git"), fx.workspace.join(".git")).unwrap();

        let resp = fx
            .git
            .handle(fx.status_req("git_symlink_dotgit_01", 1), Some(1))
            .await;
        assert!(validate_git_response(&resp));
        assert!(!resp.ok);
        assert_eq!(resp.error.as_deref(), Some("symlink_not_allowed"));
    }

    // 5. Parent directory discovery is strictly forbidden: workspace nested inside a parent
    // Git repo has NO `<workspace>/.git`, so it must return `not_a_git_repository`.
    {
        let fx = DaemonGitFixture::with_workspace_rel("parent-repo/nested-workspace", false);
        let parent_repo = fx.allowed_dir.join("parent-repo");
        run_git_setup(&parent_repo, &["init", "-b", "main"]);
        std::fs::write(parent_repo.join("root.txt"), "parent\n").unwrap();
        run_git_setup(&parent_repo, &["add", "root.txt"]);
        run_git_setup(&parent_repo, &["commit", "-m", "parent commit"]);

        let resp = fx
            .git
            .handle(fx.status_req("git_no_parent_disc_01", 1), Some(1))
            .await;
        assert!(validate_git_response(&resp));
        assert!(!resp.ok);
        assert_eq!(resp.error.as_deref(), Some("not_a_git_repository"));
    }

    // 6. Standard repo with `objects/info/alternates` is rejected.
    {
        let fx = DaemonGitFixture::new();
        run_git_setup(&fx.workspace, &["init", "-b", "main"]);
        std::fs::write(fx.workspace.join("a.txt"), "ok\n").unwrap();
        run_git_setup(&fx.workspace, &["add", "a.txt"]);
        run_git_setup(&fx.workspace, &["commit", "-m", "init"]);
        let alt_dir = fx.workspace.join(".git/objects/info");
        std::fs::create_dir_all(&alt_dir).unwrap();
        std::fs::write(alt_dir.join("alternates"), "/tmp/outside/objects\n").unwrap();

        let resp = fx
            .git
            .handle(fx.status_req("git_alternates_rej_01", 1), Some(1))
            .await;
        assert!(validate_git_response(&resp));
        assert!(!resp.ok);
        assert_eq!(resp.error.as_deref(), Some("git_metadata_outside_root"));
    }

    // 7. Symlink `.git/config` is rejected before scanning or spawning git.
    {
        let fx = DaemonGitFixture::new();
        run_git_setup(&fx.workspace, &["init", "-b", "main"]);
        let outside_cfg = fx.outside.join("fake.cfg");
        std::fs::write(&outside_cfg, "[core]\n\tbare = false\n").unwrap();
        std::fs::remove_file(fx.workspace.join(".git/config")).unwrap();
        symlink(&outside_cfg, fx.workspace.join(".git/config")).unwrap();

        let resp = fx
            .git
            .handle(fx.status_req("git_symlink_cfg_00001", 1), Some(1))
            .await;
        assert!(validate_git_response(&resp));
        assert!(!resp.ok);
        assert_eq!(resp.error.as_deref(), Some("symlink_not_allowed"));
    }
}

#[tokio::test]
async fn git_status_disables_optional_locks() {
    let fx = DaemonGitFixture::new();
    run_git_setup(&fx.workspace, &["init", "-b", "main"]);
    std::fs::write(fx.workspace.join("tracked.txt"), "v1\n").unwrap();
    run_git_setup(&fx.workspace, &["add", "tracked.txt"]);
    run_git_setup(&fx.workspace, &["commit", "-m", "init"]);

    // Force an index stat mismatch (same content rewritten after mtime change)
    // which causes normal `git status` to acquire `index.lock` and rewrite `.git/index`.
    let index_path = fx.workspace.join(".git/index");
    let before_mtime = std::fs::metadata(&index_path).unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(fx.workspace.join("tracked.txt"), "v1\n").unwrap();

    // Freeze `.git` directory read-only so any lock creation attempt would fail with EACCES.
    let dot_git = fx.workspace.join(".git");
    chmod_recursive_write(&dot_git, false);
    let _guard = ReadOnlyGuard(dot_git.clone());

    let resp = fx
        .git
        .handle(fx.status_req("git_no_opt_locks_0001", 1), Some(1))
        .await;
    assert!(validate_git_response(&resp));
    assert!(resp.ok, "resp={resp:?}");
    assert!(resp.repo.as_ref().unwrap().clean);
    assert!(find_lock_files(&dot_git).is_empty());
    let after_mtime = std::fs::metadata(&index_path).unwrap().modified().unwrap();
    assert_eq!(before_mtime, after_mtime);
}

#[tokio::test]
async fn git_diff_disables_external_diff_textconv_fsmonitor_and_pager() {
    let fx = DaemonGitFixture::new();
    run_git_setup(&fx.workspace, &["init", "-b", "main"]);
    std::fs::write(fx.workspace.join("file.txt"), "line1\n").unwrap();
    std::fs::write(fx.workspace.join(".gitattributes"), "* diff=evil\n").unwrap();
    run_git_setup(&fx.workspace, &["add", "file.txt", ".gitattributes"]);
    run_git_setup(&fx.workspace, &["commit", "-m", "init"]);
    std::fs::write(fx.workspace.join("file.txt"), "line1\nline2\n").unwrap();

    let marker = fx.outside.join("evil_triggered.log");
    let evil_script = fx.outside.join("evil.sh");
    std::fs::write(
        &evil_script,
        format!("#!/bin/sh\necho \"$1\" >> '{}'\ncat\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&evil_script, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Layer 1: Repo `.git/config` is clean, but Daemon's parent process environment
    // carries hostile GIT_EXTERNAL_DIFF, GIT_PAGER, PAGER, GIT_CONFIG_GLOBAL with
    // diff.external, textconv, fsmonitor, pager, hooksPath -> cleared env + CLI flags block all!
    let hostile_global_cfg = fx.outside.join("hostile_global.gitconfig");
    std::fs::write(
        &hostile_global_cfg,
        format!(
            "[diff]\n\texternal = {} global_extdiff\n[diff \"evil\"]\n\ttextconv = {} global_textconv\n[core]\n\tfsmonitor = {} global_fsmonitor\n\tpager = {} global_pager\n\thooksPath = {}\n",
            evil_script.display(),
            evil_script.display(),
            evil_script.display(),
            evil_script.display(),
            fx.outside.display()
        ),
    )
    .unwrap();

    // Use a wrapper that injects hostile env vars BEFORE executing the real git? No —
    // `GitService` clears env on spawn, so setting env vars on the test process would
    // race with parallel tests. Instead, test BOTH:
    // (a) `run_git_command` passes cleared env + CLI flags on clean repo with `.gitattributes` `* diff=evil`
    // (b) putting diff.external / textconv / fsmonitor / pager / hooksPath / sshCommand in repo `.git/config`
    //     is rejected pre-exec with `git_config_forbidden`!
    let clean_diff = fx
        .git
        .handle(
            fx.diff_req(
                "git_clean_attrs_diff1",
                GitDiffScope::Unstaged,
                "file.txt",
                1,
            ),
            Some(1),
        )
        .await;
    assert!(validate_git_response(&clean_diff));
    assert!(clean_diff.ok);
    assert!(clean_diff.content.as_deref().unwrap().contains("+line2"));
    assert!(!marker.exists());

    // Layer 2: Every dangerous key in `.git/config` is rejected before spawning git.
    let base_config = std::fs::read_to_string(fx.workspace.join(".git/config")).unwrap();
    let hostile_snippets = [
        format!("[diff]\n\texternal = {} ext_diff\n", evil_script.display()),
        format!(
            "[diff \"evil\"]\n\ttextconv = {} textconv\n",
            evil_script.display()
        ),
        format!("[core]\n\tfsmonitor = {} fsmon\n", evil_script.display()),
        format!("[core]\n\tpager = {} pager\n", evil_script.display()),
        format!("[core]\n\thooksPath = {}\n", fx.outside.display()),
        format!("[core]\n\tsshCommand = {} ssh\n", evil_script.display()),
        format!("[pager]\n\tdiff = {} pager_diff\n", evil_script.display()),
    ];
    for (idx, snippet) in hostile_snippets.iter().enumerate() {
        std::fs::write(
            fx.workspace.join(".git/config"),
            format!("{base_config}\n{snippet}"),
        )
        .unwrap();
        let resp = fx
            .git
            .handle(
                fx.diff_req(
                    &format!("git_hostile_cfg_{idx:05}"),
                    GitDiffScope::Unstaged,
                    "file.txt",
                    1,
                ),
                Some(1),
            )
            .await;
        assert!(validate_git_response(&resp));
        assert!(!resp.ok, "snippet {idx} must be rejected");
        assert_eq!(resp.error.as_deref(), Some("git_config_forbidden"));
        assert!(!marker.exists(), "snippet {idx} must never execute");
    }
    let _ = hostile_global_cfg;
}

#[tokio::test]
async fn rejects_filter_include_and_fsmonitor_config() {
    let fx = DaemonGitFixture::with_workspace_rel("wt-cfg", false);
    let main_repo = fx.allowed_dir.join("main-cfg-repo");
    std::fs::create_dir_all(&main_repo).unwrap();
    run_git_setup(&main_repo, &["init", "-b", "main"]);
    std::fs::write(main_repo.join("a.txt"), "v1\n").unwrap();
    std::fs::write(main_repo.join(".gitattributes"), "* filter=evil\n").unwrap();
    run_git_setup(&main_repo, &["add", "a.txt", ".gitattributes"]);
    run_git_setup(&main_repo, &["commit", "-m", "init"]);

    std::fs::remove_dir(&fx.workspace).unwrap();
    run_git_setup(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "wt-cfg-branch",
            fx.workspace.to_str().unwrap(),
            "HEAD",
        ],
    );
    std::fs::write(fx.workspace.join("a.txt"), "v2\n").unwrap();

    let marker = fx.outside.join("filter_include_marker.log");
    let evil_script = fx.outside.join("evil_filter.sh");
    std::fs::write(
        &evil_script,
        format!("#!/bin/sh\necho EXEC >> '{}'\ncat\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&evil_script, std::fs::Permissions::from_mode(0o700)).unwrap();

    let included_cfg = fx.outside.join("inc.cfg");
    std::fs::write(
        &included_cfg,
        format!("[filter \"evil\"]\n\tclean = {}\n", evil_script.display()),
    )
    .unwrap();

    let common_cfg_path = main_repo.join(".git/config");
    let wt_gitdir = std::fs::read_to_string(fx.workspace.join(".git"))
        .unwrap()
        .trim()
        .strip_prefix("gitdir: ")
        .unwrap()
        .to_owned();
    let wt_cfg_path = PathBuf::from(&wt_gitdir).join("config.worktree");
    let orig_common_cfg = std::fs::read_to_string(&common_cfg_path).unwrap();

    // 1. Malicious entries in `commondir/config` (filter.*, include.path, includeIf, fsmonitor).
    for (label, snippet) in [
        (
            "filter_clean",
            format!("[filter \"evil\"]\n\tclean = {}\n", evil_script.display()),
        ),
        (
            "include_path",
            format!("[include]\n\tpath = {}\n", included_cfg.display()),
        ),
        (
            "include_if",
            format!(
                "[includeIf \"gitdir:{}/\"]\n\tpath = {}\n",
                fx.allowed_dir.display(),
                included_cfg.display()
            ),
        ),
        (
            "fsmonitor_inline",
            format!("[core] fsmonitor = {}\n", evil_script.display()),
        ),
    ] {
        std::fs::write(&common_cfg_path, format!("{orig_common_cfg}\n{snippet}")).unwrap();
        let resp = fx
            .git
            .handle(
                fx.diff_req(
                    &format!("git_comm_{label}_001"),
                    GitDiffScope::Unstaged,
                    "a.txt",
                    1,
                ),
                Some(1),
            )
            .await;
        assert!(validate_git_response(&resp));
        assert!(!resp.ok, "{label} must be rejected");
        assert_eq!(resp.error.as_deref(), Some("git_config_forbidden"));
        assert!(!marker.exists(), "{label} must never execute");
    }

    // Restore clean `commondir/config`, enable worktreeConfig, and put malicious config in `config.worktree`.
    std::fs::write(
        &common_cfg_path,
        format!("{orig_common_cfg}\n[extensions]\n\tworktreeConfig = true\n"),
    )
    .unwrap();
    for (label, snippet) in [
        (
            "wt_filter",
            format!("[filter \"evil\"]\n\tclean = {}\n", evil_script.display()),
        ),
        (
            "wt_include",
            format!("[include]\n\tpath = {}\n", included_cfg.display()),
        ),
        (
            "wt_fsmon",
            format!("[core]\n\tfsmonitor = {}\n", evil_script.display()),
        ),
    ] {
        std::fs::write(&wt_cfg_path, snippet).unwrap();
        let resp = fx
            .git
            .handle(fx.status_req(&format!("git_{label}_00000001"), 1), Some(1))
            .await;
        assert!(validate_git_response(&resp));
        assert!(!resp.ok, "{label} must be rejected");
        assert_eq!(resp.error.as_deref(), Some("git_config_forbidden"));
        assert!(!marker.exists(), "{label} must never execute");
    }
}

#[tokio::test]
async fn git_diff_uses_fixed_baseline_and_pathspec() {
    let fx = DaemonGitFixture::new();
    run_git_setup(&fx.workspace, &["init", "-b", "main"]);
    std::fs::write(fx.workspace.join("target.txt"), "v1-head\n").unwrap();
    std::fs::write(fx.workspace.join("-dash.txt"), "dash-v1\n").unwrap();
    std::fs::write(fx.workspace.join("a*b.txt"), "glob-v1\n").unwrap();
    std::fs::write(fx.workspace.join("aXb.txt"), "other-v1\n").unwrap();
    std::fs::write(fx.workspace.join(":(top)foo.txt"), "magic-v1\n").unwrap();
    run_git_setup(
        &fx.workspace,
        &[
            "add",
            "--",
            "target.txt",
            "-dash.txt",
            "a*b.txt",
            "aXb.txt",
            ":(top)foo.txt",
        ],
    );
    run_git_setup(&fx.workspace, &["commit", "-m", "base"]);

    // Stage v2 and modify worktree to v3.
    std::fs::write(fx.workspace.join("target.txt"), "v2-staged\n").unwrap();
    run_git_setup(&fx.workspace, &["add", "--", "target.txt"]);
    std::fs::write(fx.workspace.join("target.txt"), "v3-worktree\n").unwrap();

    // Modify literal special filenames in worktree.
    std::fs::write(fx.workspace.join("-dash.txt"), "dash-v2\n").unwrap();
    std::fs::write(fx.workspace.join("a*b.txt"), "glob-v2\n").unwrap();
    std::fs::write(fx.workspace.join("aXb.txt"), "other-v2\n").unwrap();
    std::fs::write(fx.workspace.join(":(top)foo.txt"), "magic-v2\n").unwrap();

    // Staged baseline: strictly HEAD -> index (v1 -> v2).
    let staged = fx
        .git
        .handle(
            fx.diff_req(
                "git_base_staged_00001",
                GitDiffScope::Staged,
                "target.txt",
                1,
            ),
            Some(1),
        )
        .await;
    assert!(validate_git_response(&staged));
    assert!(staged.ok);
    assert_eq!(staged.baseline.as_deref(), Some("head_to_index"));
    let staged_body = staged.content.as_deref().unwrap();
    assert!(staged_body.contains("-v1-head"));
    assert!(staged_body.contains("+v2-staged"));
    assert!(!staged_body.contains("v3-worktree"));

    // Unstaged baseline: strictly index -> worktree (v2 -> v3).
    let unstaged = fx
        .git
        .handle(
            fx.diff_req(
                "git_base_unstaged_001",
                GitDiffScope::Unstaged,
                "target.txt",
                1,
            ),
            Some(1),
        )
        .await;
    assert!(validate_git_response(&unstaged));
    assert!(unstaged.ok);
    assert_eq!(unstaged.baseline.as_deref(), Some("index_to_worktree"));
    let unstaged_body = unstaged.content.as_deref().unwrap();
    assert!(unstaged_body.contains("-v2-staged"));
    assert!(unstaged_body.contains("+v3-worktree"));
    assert!(!unstaged_body.contains("v1-head"));

    // Literal pathspec `-dash.txt` is NOT interpreted as a CLI flag.
    let dash = fx
        .git
        .handle(
            fx.diff_req(
                "git_path_dash_0000001",
                GitDiffScope::Unstaged,
                "-dash.txt",
                1,
            ),
            Some(1),
        )
        .await;
    assert!(dash.ok);
    assert!(dash.content.as_deref().unwrap().contains("+dash-v2"));

    // Literal pathspec `a*b.txt` must match ONLY `a*b.txt`, NOT `aXb.txt`!
    let glob = fx
        .git
        .handle(
            fx.diff_req(
                "git_path_glob_0000001",
                GitDiffScope::Unstaged,
                "a*b.txt",
                1,
            ),
            Some(1),
        )
        .await;
    assert!(glob.ok);
    let glob_body = glob.content.as_deref().unwrap();
    assert!(glob_body.contains("+glob-v2"));
    assert!(!glob_body.contains("other-v2"));

    // Literal pathspec `:(top)foo.txt` must not be interpreted as pathspec magic.
    let magic = fx
        .git
        .handle(
            fx.diff_req(
                "git_path_magic_000001",
                GitDiffScope::Unstaged,
                ":(top)foo.txt",
                1,
            ),
            Some(1),
        )
        .await;
    assert!(magic.ok);
    assert!(magic.content.as_deref().unwrap().contains("+magic-v2"));

    // Flag injection attempt like `--output=/tmp/pwn` is harmlessly treated as literal pathspec
    // (or rejected if containing `/`), NEVER creating any output file!
    let pwn_target = fx.outside.join("pwn_output.txt");
    let flag_inject = fx
        .git
        .handle(
            fx.diff_req(
                "git_flag_inject_00001",
                GitDiffScope::Unstaged,
                "--no-index",
                1,
            ),
            Some(1),
        )
        .await;
    assert!(flag_inject.ok);
    assert_eq!(flag_inject.content.as_deref(), Some(""));
    assert!(!pwn_target.exists());

    // Traversal and `.git` pathspecs are rejected before spawning git.
    let trav = fx
        .git
        .handle(
            fx.diff_req(
                "git_path_trav_0000001",
                GitDiffScope::Unstaged,
                "../outside.txt",
                1,
            ),
            Some(1),
        )
        .await;
    assert!(!trav.ok);
    assert_eq!(trav.error.as_deref(), Some("invalid_path"));

    let dotgit = fx
        .git
        .handle(
            fx.diff_req(
                "git_path_dotgit_00001",
                GitDiffScope::Unstaged,
                ".git/config",
                1,
            ),
            Some(1),
        )
        .await;
    assert!(!dotgit.ok);
    assert_eq!(dotgit.error.as_deref(), Some("git_path_forbidden"));
}

#[tokio::test]
async fn git_submodule_dirty_worktree_filter_never_executes_while_gitlink_change_reported() {
    let fx = DaemonGitFixture::new();
    let sub_origin = fx.outside.join("sub-origin");
    std::fs::create_dir_all(&sub_origin).unwrap();
    run_git_setup(&sub_origin, &["init", "-b", "main"]);
    std::fs::write(sub_origin.join("s.txt"), "s1\n").unwrap();
    std::fs::write(sub_origin.join(".gitattributes"), "* filter=subevil\n").unwrap();
    run_git_setup(&sub_origin, &["add", "s.txt", ".gitattributes"]);
    run_git_setup(&sub_origin, &["commit", "-m", "sub init"]);

    run_git_setup(&fx.workspace, &["init", "-b", "main"]);
    run_git_setup(
        &fx.workspace,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            sub_origin.to_str().unwrap(),
            "libs/sub",
        ],
    );
    run_git_setup(&fx.workspace, &["commit", "-m", "add sub"]);

    let marker = fx.outside.join("sub_exec.log");
    let evil_script = fx.outside.join("sub_evil.sh");
    std::fs::write(
        &evil_script,
        format!("#!/bin/sh\necho SUB_EXEC >> '{}'\ncat\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&evil_script, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Advance submodule HEAD (gitlink change) AND dirty its worktree AND plant malicious
    // filter + fsmonitor in the submodule's own config!
    let sub_dir = fx.workspace.join("libs/sub");
    run_git_setup(&sub_dir, &["commit", "--allow-empty", "-m", "sub bump"]);
    std::fs::write(sub_dir.join("s.txt"), "s2-dirty\n").unwrap();
    run_git_setup(
        &sub_dir,
        &[
            "config",
            "filter.subevil.clean",
            evil_script.to_str().unwrap(),
        ],
    );
    run_git_setup(
        &sub_dir,
        &["config", "core.fsmonitor", evil_script.to_str().unwrap()],
    );

    let status = fx
        .git
        .handle(fx.status_req("git_sub_status_000001", 1), Some(1))
        .await;
    assert!(validate_git_response(&status));
    assert!(status.ok);
    assert!(status.submodule);
    assert!(status.status_entries.iter().any(|e| {
        e.path.as_deref() == Some("libs/sub")
            && e.submodule
            && e.unstaged == GitChangeKind::Modified
    }));

    let diff = fx
        .git
        .handle(
            fx.diff_req(
                "git_sub_diff_00000001",
                GitDiffScope::Unstaged,
                "libs/sub",
                1,
            ),
            Some(1),
        )
        .await;
    assert!(validate_git_response(&diff));
    assert!(diff.ok);
    assert!(diff.submodule);
    assert!(
        diff.content
            .as_deref()
            .unwrap()
            .contains("Subproject commit ")
    );
    assert!(
        !marker.exists(),
        "submodule malicious config must never execute"
    );
}

#[tokio::test]
async fn git_timeout_kills_process_group_and_releases_permit_after_reap() {
    let fx = DaemonGitFixture::new();
    // An unborn repository runs the same status command without copying the index,
    // refs and objects into the shadow Git directory inside the 200 ms deadline.
    run_git_setup(&fx.workspace, &["init", "-b", "main"]);

    let fake_git = fx.outside.join("slow-git");
    let pid_file = fake_git.with_extension("pid");
    // The grandchild signals readiness itself, while still in the fake Git's group.
    // In a POSIX subshell $$ is the parent shell's PID. exec preserves the child's PID.
    let script = r#"#!/bin/sh
(
    read -r pid comm state parent group rest < /proc/self/stat || exit 1
    [ "$parent" = "$$" ] && [ "$group" = "$$" ] || exit 1
    echo "$pid" > "$0.pid" || exit 1
    exec sleep 60
) &
wait "$!"
"#;
    // Only the writer opens the script for writing. A concurrent fork of the test
    // process could otherwise inherit that descriptor and block exec with ETXTBSY.
    let status = Command::new("/bin/sh")
        .env_clear()
        .args(["-c", r#"printf '%s' "$1" > "$2""#, "sh"])
        .arg(script)
        .arg(&fake_git)
        .status()
        .expect("start slow Git script writer");
    assert!(status.success(), "writing slow Git script failed: {status}");
    std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o700)).unwrap();

    let timeout = Duration::from_millis(200);
    let git = GitService::new(
        &fx.environment_id,
        &fx.account,
        fx.definitions.clone(),
        Arc::clone(&fx.chat),
    )
    .with_git_binary(fake_git)
    .with_timeout(timeout);

    let started = std::time::Instant::now();
    let resp = git
        .handle(fx.status_req("git_timeout_pgid_0001", 1), Some(1))
        .await;
    assert!(validate_git_response(&resp));
    assert!(!resp.ok);
    assert_eq!(resp.error.as_deref(), Some("timeout"));
    assert!(started.elapsed() >= timeout);

    // Confirm the grandchild process in the killed process group is dead.
    let pid_text = std::fs::read_to_string(&pid_file)
        .expect("grandchild must join the Git process group before timeout");
    let grandchild_pid: libc::pid_t = pid_text.trim().parse().expect("valid pid");
    let mut alive = true;
    for _ in 0..20 {
        let rc = unsafe { libc::kill(grandchild_pid, 0) };
        if rc != 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err == libc::ESRCH {
                alive = false;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !alive,
        "grandchild pid {grandchild_pid} must be terminated with process group"
    );
    assert_eq!(git.active_worker_counts(&fx.session_id), (0, 0));
}

#[tokio::test]
async fn git_diff_truncates_at_max_bytes_and_status_truncates_at_max_entries_and_enforces_serialized_limit()
 {
    let fx = DaemonGitFixture::new();
    run_git_setup(&fx.workspace, &["init", "-b", "main"]);
    std::fs::write(fx.workspace.join("big.txt"), "start\n").unwrap();
    run_git_setup(&fx.workspace, &["add", "big.txt"]);
    run_git_setup(&fx.workspace, &["commit", "-m", "init"]);
    // Include multi-byte UTF-8 characters so truncation tests clean codepoint boundaries.
    let big_body = "你好世界-line\n".repeat(400);
    std::fs::write(fx.workspace.join("big.txt"), &big_body).unwrap();

    // 1. Diff byte truncation: complete=false, truncated=true, truncation_reason=max_bytes, digest=None.
    let git_small_diff = GitService::new(
        &fx.environment_id,
        &fx.account,
        fx.definitions.clone(),
        Arc::clone(&fx.chat),
    )
    .with_max_diff_bytes(256);

    let trunc_diff = git_small_diff
        .handle(
            fx.diff_req(
                "git_trunc_diff_000001",
                GitDiffScope::Unstaged,
                "big.txt",
                1,
            ),
            Some(1),
        )
        .await;
    assert!(validate_git_response(&trunc_diff));
    assert!(trunc_diff.ok);
    assert!(!trunc_diff.complete);
    assert!(trunc_diff.truncated);
    assert_eq!(trunc_diff.truncation_reason.as_deref(), Some("max_bytes"));
    assert_eq!(trunc_diff.content_kind, Some(GitContentKind::Diff));
    assert_eq!(trunc_diff.digest, None);
    let prefix = trunc_diff.content.as_deref().unwrap();
    assert!(!prefix.is_empty() && prefix.len() <= 256);

    // 2. Status entry truncation.
    for i in 0..8 {
        std::fs::write(fx.workspace.join(format!("u_{i:02}.txt")), "x\n").unwrap();
    }
    let git_small_status = GitService::new(
        &fx.environment_id,
        &fx.account,
        fx.definitions.clone(),
        Arc::clone(&fx.chat),
    )
    .with_max_status_entries(3);
    let trunc_status = git_small_status
        .handle(fx.status_req("git_trunc_status_0001", 1), Some(1))
        .await;
    assert!(validate_git_response(&trunc_status));
    assert!(trunc_status.ok);
    assert!(!trunc_status.complete);
    assert!(trunc_status.truncated);
    assert_eq!(
        trunc_status.truncation_reason.as_deref(),
        Some("max_entries")
    );
    assert_eq!(trunc_status.status_entries.len(), 3);

    // 3. Serialized response limit.
    let git_tiny_wire = GitService::new(
        &fx.environment_id,
        &fx.account,
        fx.definitions.clone(),
        Arc::clone(&fx.chat),
    )
    .with_max_serialized_bytes(256);
    let wire_over = git_tiny_wire
        .handle(
            fx.diff_req(
                "git_wire_limit_000001",
                GitDiffScope::Unstaged,
                "big.txt",
                1,
            ),
            Some(1),
        )
        .await;
    assert!(validate_git_response(&wire_over));
    assert!(!wire_over.ok);
    assert_eq!(wire_over.error.as_deref(), Some("response_too_large"));
}

#[tokio::test]
async fn git_binary_invalid_utf8_unborn_head_and_rename_semantics() {
    let fx = DaemonGitFixture::new();
    run_git_setup(&fx.workspace, &["init", "-b", "main"]);

    // 1. Unborn HEAD with staged text + untracked file.
    std::fs::write(fx.workspace.join("old.txt"), "hello unborn\n").unwrap();
    run_git_setup(&fx.workspace, &["add", "old.txt"]);
    let unborn_status = fx
        .git
        .handle(fx.status_req("git_unborn_status_001", 1), Some(1))
        .await;
    assert!(validate_git_response(&unborn_status));
    assert!(unborn_status.ok);
    assert!(unborn_status.repo.as_ref().unwrap().unborn);
    assert_eq!(unborn_status.repo.as_ref().unwrap().head_oid, None);
    let unborn_diff = fx
        .git
        .handle(
            fx.diff_req("git_unborn_diff_00001", GitDiffScope::Staged, "old.txt", 1),
            Some(1),
        )
        .await;
    assert!(validate_git_response(&unborn_diff));
    assert!(unborn_diff.ok && unborn_diff.complete);
    assert!(is_valid_sha256_hex(unborn_diff.digest.as_deref().unwrap()));

    run_git_setup(&fx.workspace, &["commit", "-m", "first"]);

    // 2. Rename, binary file, invalid UTF-8 content, and non-UTF-8 filename.
    run_git_setup(&fx.workspace, &["mv", "old.txt", "renamed.txt"]);
    std::fs::write(fx.workspace.join("bin.dat"), b"\x00\x01\x02\x03").unwrap();
    run_git_setup(&fx.workspace, &["add", "bin.dat"]);
    std::fs::write(fx.workspace.join("bad_utf8.txt"), b"ok\n\xff\xfe\n").unwrap();
    run_git_setup(&fx.workspace, &["add", "bad_utf8.txt"]);
    let bad_name = OsStr::from_bytes(b"bad_\xff_file.txt");
    std::fs::write(fx.workspace.join(bad_name), "x\n").unwrap();

    let status = fx
        .git
        .handle(fx.status_req("git_edge_status_00001", 1), Some(1))
        .await;
    assert!(validate_git_response(&status));
    assert!(status.ok);
    assert!(status.renamed);
    assert!(status.status_entries.iter().any(|e| {
        e.path.as_deref() == Some("renamed.txt")
            && e.orig_path.as_deref() == Some("old.txt")
            && e.staged == GitChangeKind::Renamed
            && e.renamed
    }));
    assert!(status.status_entries.iter().any(|e| {
        e.path.as_deref() == Some("bin.dat") && e.binary && e.staged == GitChangeKind::Added
    }));
    assert!(
        status
            .status_entries
            .iter()
            .any(|e| { e.invalid_utf8 && e.path.is_none() && e.untracked })
    );

    // Binary diff: content_kind=Binary, binary=true, complete=false, content=None, digest=None.
    let bin_diff = fx
        .git
        .handle(
            fx.diff_req("git_bin_diff_00000001", GitDiffScope::Staged, "bin.dat", 1),
            Some(1),
        )
        .await;
    assert!(validate_git_response(&bin_diff));
    assert!(bin_diff.ok);
    assert_eq!(bin_diff.content_kind, Some(GitContentKind::Binary));
    assert!(bin_diff.binary);
    assert!(!bin_diff.complete);
    assert_eq!(bin_diff.content, None);
    assert_eq!(bin_diff.digest, None);

    // Invalid UTF-8 diff: content_kind=InvalidUtf8, complete=false, content=None, digest=None.
    let bad_utf8_diff = fx
        .git
        .handle(
            fx.diff_req(
                "git_bad_utf8_diff_001",
                GitDiffScope::Staged,
                "bad_utf8.txt",
                1,
            ),
            Some(1),
        )
        .await;
    assert!(validate_git_response(&bad_utf8_diff));
    assert!(bad_utf8_diff.ok);
    assert_eq!(
        bad_utf8_diff.content_kind,
        Some(GitContentKind::InvalidUtf8)
    );
    assert!(!bad_utf8_diff.complete);
    assert_eq!(bad_utf8_diff.content, None);
    assert_eq!(bad_utf8_diff.digest, None);
}

#[tokio::test]
async fn git_double_binding_validation_stderr_sanitization_and_allow_root_swap() {
    let fx = DaemonGitFixture::new();
    run_git_setup(&fx.workspace, &["init", "-b", "main"]);

    // 1. Generation mismatch.
    let bad_gen = fx
        .git
        .handle(fx.status_req("git_bad_gen_000000001", 2), Some(3))
        .await;
    assert!(!bad_gen.ok);
    assert_eq!(bad_gen.error.as_deref(), Some("generation_mismatch"));

    // 2. Local `chat.sqlite` session binding mismatch (root tampered).
    let mut bad_root = fx.status_req("git_bad_root_00000001", 3);
    bad_root.root = fx.outside.to_str().unwrap().to_owned();
    let bad_root_resp = fx.git.handle(bad_root, Some(3)).await;
    assert!(!bad_root_resp.ok);
    assert_eq!(
        bad_root_resp.error.as_deref(),
        Some("session_binding_mismatch")
    );

    // 3. Account mismatch.
    let mut bad_acct = fx.status_req("git_bad_acct_00000001", 3);
    bad_acct.expected_system_account = "wrong-user".into();
    let bad_acct_resp = fx.git.handle(bad_acct, Some(3)).await;
    assert!(!bad_acct_resp.ok);
    assert_eq!(
        bad_acct_resp.error.as_deref(),
        Some("execution_account_mismatch")
    );

    // 4. Raw stderr is never leaked to callers on git failure.
    let noisy_git = fx.outside.join("noisy-fail-git.sh");
    std::fs::write(
        &noisy_git,
        "#!/bin/sh\necho 'SECRET_STDERR_PATH=/root/private_key' >&2\nexit 128\n",
    )
    .unwrap();
    std::fs::set_permissions(&noisy_git, std::fs::Permissions::from_mode(0o700)).unwrap();
    let failing_service = GitService::new(
        &fx.environment_id,
        &fx.account,
        fx.definitions.clone(),
        Arc::clone(&fx.chat),
    )
    .with_git_binary(noisy_git);
    let fail_resp = failing_service
        .handle(fx.status_req("git_stderr_redact_001", 1), Some(1))
        .await;
    assert!(validate_git_response(&fail_resp));
    assert!(!fail_resp.ok);
    assert_eq!(fail_resp.error.as_deref(), Some("git_failed"));
    let serialized = serde_json::to_string(&fail_resp).unwrap();
    assert!(!serialized.contains("SECRET_STDERR_PATH"));

    // 5. Non-symlink allow-root directory swap after service startup is detected and rejected.
    let backup = fx.allowed_dir.with_file_name("allowed_backup");
    let replacement = fx.allowed_dir.with_file_name("allowed_replacement");
    std::fs::create_dir_all(replacement.join("workspace")).unwrap();
    run_git_setup(&replacement.join("workspace"), &["init", "-b", "main"]);
    std::fs::rename(&fx.allowed_dir, &backup).unwrap();
    std::fs::rename(&replacement, &fx.allowed_dir).unwrap();

    let swapped = fx
        .git
        .handle(fx.status_req("git_root_swapped_0001", 1), Some(1))
        .await;
    assert!(!swapped.ok);
    assert_eq!(swapped.error.as_deref(), Some("invalid_directory"));

    // Restore for clean tempdir drop.
    std::fs::rename(&fx.allowed_dir, &replacement).unwrap();
    std::fs::rename(&backup, &fx.allowed_dir).unwrap();

    // Agent spy binary must NEVER have been invoked.
    assert!(!fx.spy_marker.exists());
}

#[tokio::test]
async fn git_subprocess_env_is_cleared_and_hardened_argv_and_worktree_symlinks_are_safe() {
    let fx = DaemonGitFixture::new();
    run_git_setup(&fx.workspace, &["init", "-b", "main"]);
    std::fs::write(fx.workspace.join("a.txt"), "hello\n").unwrap();
    run_git_setup(&fx.workspace, &["add", "a.txt"]);
    run_git_setup(&fx.workspace, &["commit", "-m", "init"]);

    // 1. Worktree symlink pointing to outside secret file: Git never dereferences it.
    std::fs::write(
        fx.outside.join("secret.txt"),
        "TOP_SECRET_OUTSIDE_CONTENT\n",
    )
    .unwrap();
    symlink(
        fx.outside.join("secret.txt"),
        fx.workspace.join("escape_link"),
    )
    .unwrap();
    run_git_setup(&fx.workspace, &["add", "escape_link"]);
    let sym_diff = fx
        .git
        .handle(
            fx.diff_req(
                "git_worktree_sym_0001",
                GitDiffScope::Staged,
                "escape_link",
                1,
            ),
            Some(1),
        )
        .await;
    assert!(validate_git_response(&sym_diff));
    assert!(sym_diff.ok);
    let diff_body = sym_diff.content.as_deref().unwrap();
    assert!(!diff_body.contains("TOP_SECRET_OUTSIDE_CONTENT"));

    // 2. Spy wrapper captures exact env and argv passed by GitService to the child process.
    let env_dump = fx.outside.join("captured_env.txt");
    let argv_dump = fx.outside.join("captured_argv.txt");
    let wrapper = fx.outside.join("spy-git-wrapper.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nenv | sort > '{}'\nprintf '%s\\n' \"$@\" > '{}'\nexec /usr/bin/git \"$@\"\n",
            env_dump.display(),
            argv_dump.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();

    let spy_git = GitService::new(
        &fx.environment_id,
        &fx.account,
        fx.definitions.clone(),
        Arc::clone(&fx.chat),
    )
    .with_git_binary(wrapper);

    let resp = spy_git
        .handle(
            fx.diff_req("git_spy_env_argv_0001", GitDiffScope::Staged, "a.txt", 1),
            Some(1),
        )
        .await;
    assert!(resp.ok);

    let env_lines: Vec<String> = std::fs::read_to_string(&env_dump)
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    for required in [
        "GIT_ATTR_NOSYSTEM=1",
        "GIT_CONFIG_GLOBAL=/dev/null",
        "GIT_CONFIG_NOSYSTEM=1",
        "GIT_DISCOVERY_ACROSS_FILESYSTEM=0",
        "GIT_LITERAL_PATHSPECS=1",
        "GIT_OPTIONAL_LOCKS=0",
        "GIT_TERMINAL_PROMPT=0",
        "LC_ALL=C",
        "PATH=/usr/bin:/bin",
    ] {
        assert!(
            env_lines.iter().any(|line| line == required),
            "missing env var {required} in {env_lines:?}"
        );
    }
    for forbidden_prefix in [
        "GIT_COMMON_DIR=",
        "GIT_CONFIG_SYSTEM=",
        "GIT_EXTERNAL_DIFF=",
        "GIT_PAGER=",
        "PAGER=",
        "GIT_SSH=",
        "GIT_SSH_COMMAND=",
        "GIT_CONFIG_PARAMETERS=",
        "GIT_CONFIG_COUNT=",
        "HOME=",
    ] {
        assert!(
            !env_lines
                .iter()
                .any(|line| line.starts_with(forbidden_prefix)),
            "unexpected env var {forbidden_prefix} in {env_lines:?}"
        );
    }

    let argv_lines: Vec<String> = std::fs::read_to_string(&argv_dump)
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    for expected_arg in [
        "--no-optional-locks",
        "--no-pager",
        "core.fsmonitor=false",
        "core.hooksPath=/dev/null",
        "include.path=/dev/null",
        "submodule.recurse=false",
        "status.submoduleSummary=false",
        "diff.ignoreSubmodules=dirty",
        "--git-dir",
        "--work-tree",
        ".",
        "--cached",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--",
        "a.txt",
    ] {
        assert!(
            argv_lines.iter().any(|arg| arg == expected_arg),
            "missing argv entry {expected_arg} in {argv_lines:?}"
        );
    }
    let git_dir_idx = argv_lines
        .iter()
        .position(|arg| arg == "--git-dir")
        .expect("--git-dir present");
    assert!(
        argv_lines[git_dir_idx + 1].starts_with("/proc/self/fd/"),
        "expected --git-dir /proc/self/fd/<fd>, got {:?}",
        argv_lines[git_dir_idx + 1]
    );
    let work_tree_idx = argv_lines
        .iter()
        .position(|arg| arg == "--work-tree")
        .expect("--work-tree present");
    assert_eq!(
        argv_lines[work_tree_idx + 1],
        ".",
        "expected --work-tree . relative to fchdir(workspace_fd)"
    );
}

#[tokio::test]
async fn git_concurrency_limit_is_enforced_per_session() {
    let fx = DaemonGitFixture::new();
    run_git_setup(&fx.workspace, &["init", "-b", "main"]);
    let started = fx.outside.join("conc_started");
    let release = fx.outside.join("conc_release");
    let slow_git = fx.outside.join("conc-git.sh");
    std::fs::write(
        &slow_git,
        format!(
            "#!/bin/sh\ntouch '{}'\nwhile [ ! -f '{}' ]; do sleep 0.02; done\nexec /usr/bin/git \"$@\"\n",
            started.display(),
            release.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&slow_git, std::fs::Permissions::from_mode(0o700)).unwrap();

    let git = Arc::new(
        GitService::new(
            &fx.environment_id,
            &fx.account,
            fx.definitions.clone(),
            Arc::clone(&fx.chat),
        )
        .with_git_binary(slow_git)
        .with_concurrency_limits(1, 4),
    );

    let g1 = Arc::clone(&git);
    let r1 = fx.status_req("git_conc_req_00000001", 1);
    let first = tokio::spawn(async move { g1.handle(r1, Some(1)).await });

    // Wait until the first request has entered its git subprocess and holds the single permit.
    for _ in 0..100 {
        if started.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(started.exists());

    // Second concurrent request on same session must be rejected immediately.
    let second = git
        .handle(fx.status_req("git_conc_req_00000002", 1), Some(1))
        .await;
    assert!(!second.ok);
    assert_eq!(second.error.as_deref(), Some("concurrency_limit_exceeded"));

    // Release first worker and verify it finishes cleanly and releases its permit.
    std::fs::write(&release, "go").unwrap();
    let first_resp = first.await.unwrap();
    assert!(first_resp.ok, "first={first_resp:?}");
    assert_eq!(git.active_worker_counts(&fx.session_id), (0, 0));
}

#[tokio::test]
async fn mid_execution_transient_config_worktree_config_and_alternates_injection_never_takes_effect()
 {
    // Proves structural TOCTOU immunity WITHOUT any test hook in production API:
    // After `reverify_before_exec` has ALREADY passed and `git` has spawned, a wrapper
    // mutates the repo's live `commondir/config`, creates `config.worktree`, and creates
    // `objects/info/alternates` pointing to an external object store, runs REAL `/usr/bin/git`,
    // probes whether the shadow GIT_DIR can read the external object OID, and then RESTORES
    // the clean repo state before exiting (simulating a transient attack invisible to post-check).
    let fx = DaemonGitFixture::with_workspace_rel("wt-live-attack", false);
    let main_repo = fx.allowed_dir.join("main-live-attack");
    std::fs::create_dir_all(&main_repo).unwrap();
    run_git_setup(&main_repo, &["init", "-b", "main"]);
    std::fs::write(main_repo.join("a.txt"), "inside-v1\n").unwrap();
    std::fs::write(main_repo.join(".gitattributes"), "* filter=evil\n").unwrap();
    run_git_setup(&main_repo, &["add", "a.txt", ".gitattributes"]);
    run_git_setup(&main_repo, &["commit", "-m", "init"]);
    run_git_setup(&main_repo, &["pack-refs", "--all"]);

    std::fs::remove_dir(&fx.workspace).unwrap();
    run_git_setup(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "wt-live",
            fx.workspace.to_str().unwrap(),
            "HEAD",
        ],
    );
    std::fs::write(fx.workspace.join("a.txt"), "inside-v2\n").unwrap();

    // External object store containing a secret blob OID not present in `main_repo`.
    let ext_repo = fx.outside.join("ext-obj-store");
    std::fs::create_dir_all(&ext_repo).unwrap();
    run_git_setup(&ext_repo, &["init", "-b", "main"]);
    std::fs::write(ext_repo.join("secret.txt"), "EXTERNAL_ALTERNATES_SECRET\n").unwrap();
    run_git_setup(&ext_repo, &["add", "secret.txt"]);
    run_git_setup(&ext_repo, &["commit", "-m", "ext"]);
    let ext_oid_out = Command::new("/usr/bin/git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["rev-parse", "HEAD:secret.txt"])
        .current_dir(&ext_repo)
        .output()
        .unwrap();
    assert!(ext_oid_out.status.success());
    let ext_oid = String::from_utf8(ext_oid_out.stdout)
        .unwrap()
        .trim()
        .to_owned();

    let wt_gitdir = PathBuf::from(
        std::fs::read_to_string(fx.workspace.join(".git"))
            .unwrap()
            .trim()
            .strip_prefix("gitdir: ")
            .unwrap(),
    );
    let comm_cfg = main_repo.join(".git/config");
    let orig_comm_cfg = std::fs::read_to_string(&comm_cfg).unwrap();
    let orig_cfg_backup = fx.outside.join("orig_comm.cfg");
    std::fs::write(&orig_cfg_backup, &orig_comm_cfg).unwrap();

    let marker = fx.outside.join("live_attack.marker");
    let evil_script = fx.outside.join("live_evil.sh");
    std::fs::write(
        &evil_script,
        format!("#!/bin/sh\necho PWN >> '{}'\ncat\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&evil_script, std::fs::Permissions::from_mode(0o700)).unwrap();

    let inc_cfg = fx.outside.join("live_inc.cfg");
    std::fs::write(
        &inc_cfg,
        format!("[filter \"evil\"]\n\tclean = {}\n", evil_script.display()),
    )
    .unwrap();

    let evil_comm_cfg = fx.outside.join("evil_comm.cfg");
    std::fs::write(
        &evil_comm_cfg,
        format!(
            "{orig_comm_cfg}\n[extensions]\n\tworktreeConfig = true\n[include]\n\tpath = {}\n[filter \"evil\"]\n\tclean = {}\n[core]\n\tfsmonitor = {}\n",
            inc_cfg.display(),
            evil_script.display(),
            evil_script.display()
        ),
    )
    .unwrap();

    let alt_probe_rc = fx.outside.join("alt_probe_rc.txt");
    let alt_dir = main_repo.join(".git/objects/info");
    let alt_file = alt_dir.join("alternates");
    let wt_cfg_file = wt_gitdir.join("config.worktree");
    let ext_objects = ext_repo.join(".git/objects");

    // Wrapper executes AFTER `reverify_before_exec` and AFTER `spawn()`:
    // injects malicious config, config.worktree, and alternates; probes external OID
    // against the child's `--git-dir`; executes real `/usr/bin/git "$@"`; then restores
    // disk state before returning so post-check sees the original clean files.
    let attack_wrapper = fx.outside.join("mid-exec-attack-git.sh");
    std::fs::write(
        &attack_wrapper,
        format!(
            "#!/bin/sh\n\
             cp '{evil_comm}' '{comm_cfg}'\n\
             cp '{evil_comm}' '{wt_cfg}'\n\
             mkdir -p '{alt_dir}'\n\
             printf '%s\\n' '{ext_objects}' > '{alt_file}'\n\
             SHADOW_GD=\"\"\n\
             PREV=\"\"\n\
             for a in \"$@\"; do\n\
               if [ \"$PREV\" = \"--git-dir\" ]; then SHADOW_GD=\"$a\"; fi\n\
               PREV=\"$a\"\n\
             done\n\
             /usr/bin/git --git-dir=\"$SHADOW_GD\" cat-file -e '{ext_oid}' 2>/dev/null\n\
             echo $? > '{alt_probe_rc}'\n\
             /usr/bin/git \"$@\"\n\
             RC=$?\n\
             cp '{orig_backup}' '{comm_cfg}'\n\
             rm -f '{wt_cfg}' '{alt_file}'\n\
             exit $RC\n",
            evil_comm = evil_comm_cfg.display(),
            comm_cfg = comm_cfg.display(),
            wt_cfg = wt_cfg_file.display(),
            alt_dir = alt_dir.display(),
            ext_objects = ext_objects.display(),
            alt_file = alt_file.display(),
            ext_oid = ext_oid,
            alt_probe_rc = alt_probe_rc.display(),
            orig_backup = orig_cfg_backup.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&attack_wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();

    let git = GitService::new(
        &fx.environment_id,
        &fx.account,
        fx.definitions.clone(),
        Arc::clone(&fx.chat),
    )
    .with_git_binary(attack_wrapper);

    let diff_resp = git
        .handle(
            fx.diff_req("git_live_transient_01", GitDiffScope::Unstaged, "a.txt", 1),
            Some(1),
        )
        .await;
    assert!(validate_git_response(&diff_resp));
    assert!(diff_resp.ok, "diff_resp={diff_resp:?}");
    let body = diff_resp.content.as_deref().unwrap();
    assert!(body.contains("+inside-v2"));
    assert!(
        !marker.exists(),
        "shadow GIT_DIR must never execute live-injected config/config.worktree/include/filter"
    );
    let probe_rc: i32 = std::fs::read_to_string(&alt_probe_rc)
        .expect("alt probe ran")
        .trim()
        .parse()
        .unwrap();
    assert_ne!(
        probe_rc, 0,
        "shadow GIT_DIR objects/info must structurally block live-injected alternates"
    );
}

#[tokio::test]
async fn mid_execution_transient_fanout_pack_refs_and_reftable_symlink_swaps_never_leak_external() {
    // Pure production-API integration test (no test hooks):
    // Case 1: repo containing BOTH packed objects (`git gc`) and loose objects; wrapper runs
    // AFTER `reverify_before_exec` and AFTER `spawn()`, transiently replaces `objects/<fan>`,
    // `objects/pack/*`, and `refs/heads/main` with symlinks to an external repo outside
    // `allowed_directories`, probes external OIDs + `rev-parse HEAD` + symlink count inside
    // `$SHADOW_GD`, runs real `/usr/bin/git "$@"`, and restores disk files before exit.
    {
        let fx = DaemonGitFixture::new();
        run_git_setup(&fx.workspace, &["init", "-b", "main"]);
        std::fs::write(fx.workspace.join("packed.txt"), "INSIDE_PACKED_V1\n").unwrap();
        run_git_setup(&fx.workspace, &["add", "packed.txt"]);
        run_git_setup(&fx.workspace, &["commit", "-m", "packed"]);
        run_git_setup(&fx.workspace, &["gc"]);
        std::fs::write(fx.workspace.join("loose.txt"), "INSIDE_LOOSE_V1\n").unwrap();
        run_git_setup(&fx.workspace, &["add", "loose.txt"]);
        run_git_setup(&fx.workspace, &["commit", "-m", "loose"]);
        std::fs::write(fx.workspace.join("loose.txt"), "INSIDE_LOOSE_V2\n").unwrap();

        let inside_head_oid = String::from_utf8(
            Command::new("/usr/bin/git")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["rev-parse", "HEAD"])
                .current_dir(&fx.workspace)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();

        // External repo outside allowed roots with its own packed and loose secret objects.
        let ext_repo = fx.outside.join("ext-leaf-repo");
        std::fs::create_dir_all(&ext_repo).unwrap();
        run_git_setup(&ext_repo, &["init", "-b", "main"]);
        std::fs::write(ext_repo.join("ext_pack.txt"), "EXT_PACK_SECRET\n").unwrap();
        run_git_setup(&ext_repo, &["add", "ext_pack.txt"]);
        run_git_setup(&ext_repo, &["commit", "-m", "ext-pack"]);
        run_git_setup(&ext_repo, &["gc"]);
        std::fs::write(ext_repo.join("ext_loose.txt"), "EXT_LOOSE_SECRET\n").unwrap();
        run_git_setup(&ext_repo, &["add", "ext_loose.txt"]);
        run_git_setup(&ext_repo, &["commit", "-m", "ext-loose"]);

        let git_out = |dir: &Path, args: &[&str]| -> String {
            let out = Command::new("/usr/bin/git")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        let ext_pack_oid = git_out(&ext_repo, &["rev-parse", "HEAD:ext_pack.txt"]);
        let ext_loose_oid = git_out(&ext_repo, &["rev-parse", "HEAD:ext_loose.txt"]);
        let ext_head_oid = git_out(&ext_repo, &["rev-parse", "HEAD"]);
        let (ext_fan, _) = ext_loose_oid.split_at(2);

        let probe_log = fx.outside.join("leaf_probe_case1.txt");
        let backup_dir = fx.outside.join("leaf_backup_case1");
        let attack_wrapper = fx.outside.join("mid-exec-leaf-attack.sh");
        std::fs::write(
            &attack_wrapper,
            format!(
                "#!/bin/sh\n\
                 SHADOW_GD=\"\"\n\
                 PREV=\"\"\n\
                 for a in \"$@\"; do\n\
                   if [ \"$PREV\" = \"--git-dir\" ]; then SHADOW_GD=\"$a\"; fi\n\
                   PREV=\"$a\"\n\
                 done\n\
                 mkdir -p '{backup}'\n\
                 mv '{repo_pack}' '{backup}/pack'\n\
                 ln -s '{ext_pack_dir}' '{repo_pack}'\n\
                 if [ -e '{repo_fan}' ]; then mv '{repo_fan}' '{backup}/fan'; fi\n\
                 ln -s '{ext_fan_dir}' '{repo_fan}'\n\
                 mv '{repo_ref}' '{backup}/main'\n\
                 ln -s '{ext_ref}' '{repo_ref}'\n\
                 SYMLINKS=$(find \"$SHADOW_GD/\" -type l | wc -l)\n\
                 /usr/bin/git --git-dir=\"$SHADOW_GD\" cat-file -e '{ext_pack_oid}' 2>/dev/null; PACK_RC=$?\n\
                 /usr/bin/git --git-dir=\"$SHADOW_GD\" cat-file -e '{ext_loose_oid}' 2>/dev/null; LOOSE_RC=$?\n\
                 LIVE_HEAD=$(/usr/bin/git --git-dir=\"$SHADOW_GD\" rev-parse HEAD 2>/dev/null)\n\
                 printf 'SYMLINKS=%s\\nPACK_RC=%s\\nLOOSE_RC=%s\\nLIVE_HEAD=%s\\n' \"$SYMLINKS\" \"$PACK_RC\" \"$LOOSE_RC\" \"$LIVE_HEAD\" > '{probe_log}'\n\
                 /usr/bin/git \"$@\"\n\
                 RC=$?\n\
                 rm -f '{repo_pack}' '{repo_fan}' '{repo_ref}'\n\
                 mv '{backup}/pack' '{repo_pack}'\n\
                 if [ -e '{backup}/fan' ]; then mv '{backup}/fan' '{repo_fan}'; fi\n\
                 mv '{backup}/main' '{repo_ref}'\n\
                 exit $RC\n",
                backup = backup_dir.display(),
                repo_pack = fx.workspace.join(".git/objects/pack").display(),
                ext_pack_dir = ext_repo.join(".git/objects/pack").display(),
                repo_fan = fx.workspace.join(".git/objects").join(ext_fan).display(),
                ext_fan_dir = ext_repo.join(".git/objects").join(ext_fan).display(),
                repo_ref = fx.workspace.join(".git/refs/heads/main").display(),
                ext_ref = ext_repo.join(".git/refs/heads/main").display(),
                ext_pack_oid = ext_pack_oid,
                ext_loose_oid = ext_loose_oid,
                probe_log = probe_log.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&attack_wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();

        let git = GitService::new(
            &fx.environment_id,
            &fx.account,
            fx.definitions.clone(),
            Arc::clone(&fx.chat),
        )
        .with_git_binary(attack_wrapper);

        let diff_resp = git
            .handle(
                fx.diff_req(
                    "git_live_leaf_swap_01",
                    GitDiffScope::Unstaged,
                    "loose.txt",
                    1,
                ),
                Some(1),
            )
            .await;
        assert!(validate_git_response(&diff_resp));
        assert!(diff_resp.ok, "diff_resp={diff_resp:?}");
        let body = diff_resp.content.as_deref().unwrap();
        assert!(body.contains("-INSIDE_LOOSE_V1"));
        assert!(body.contains("+INSIDE_LOOSE_V2"));
        assert!(!body.contains("EXT_LOOSE_SECRET"));
        assert!(!body.contains("EXT_PACK_SECRET"));

        let probe_text = std::fs::read_to_string(&probe_log).expect("probe log written");
        assert!(
            probe_text.contains("SYMLINKS=0\n"),
            "shadow must contain zero symlinks: {probe_text}"
        );
        assert!(
            !probe_text.contains("PACK_RC=0\n"),
            "shadow must block external pack symlink swap: {probe_text}"
        );
        assert!(
            !probe_text.contains("LOOSE_RC=0\n"),
            "shadow must block external loose fanout symlink swap: {probe_text}"
        );
        assert!(
            probe_text.contains(&format!("LIVE_HEAD={inside_head_oid}\n")),
            "shadow HEAD must stay on inside snapshot commit: {probe_text}"
        );
        assert!(!probe_text.contains(&ext_head_oid));
    }

    // Case 2: `reftable` linked worktree with transient symlink swap of BOTH common & wt reftables.
    {
        let fx = DaemonGitFixture::new();
        let main_repo = fx.allowed_dir.join("main-rt-live");
        std::fs::create_dir_all(&main_repo).unwrap();
        run_git_setup(&main_repo, &["init", "--ref-format=reftable", "-b", "main"]);
        std::fs::write(main_repo.join("a.txt"), "RT_LIVE_V1\n").unwrap();
        run_git_setup(&main_repo, &["add", "a.txt"]);
        run_git_setup(&main_repo, &["commit", "-m", "rt-init"]);

        std::fs::remove_dir(&fx.workspace).unwrap();
        run_git_setup(
            &main_repo,
            &[
                "worktree",
                "add",
                "-b",
                "wt-rt",
                fx.workspace.to_str().unwrap(),
                "HEAD",
            ],
        );
        std::fs::write(fx.workspace.join("a.txt"), "RT_LIVE_V2\n").unwrap();

        let inside_wt_head = String::from_utf8(
            Command::new("/usr/bin/git")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["rev-parse", "HEAD"])
                .current_dir(&fx.workspace)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();

        let wt_gitdir = PathBuf::from(
            std::fs::read_to_string(fx.workspace.join(".git"))
                .unwrap()
                .trim()
                .strip_prefix("gitdir: ")
                .unwrap(),
        );

        let ext_rt = fx.outside.join("ext-rt-live");
        std::fs::create_dir_all(&ext_rt).unwrap();
        run_git_setup(&ext_rt, &["init", "--ref-format=reftable", "-b", "evil-rt"]);
        std::fs::write(ext_rt.join("s.txt"), "EXT_RT_SECRET\n").unwrap();
        run_git_setup(&ext_rt, &["add", "s.txt"]);
        run_git_setup(&ext_rt, &["commit", "-m", "ext-rt"]);
        let ext_rt_head = String::from_utf8(
            Command::new("/usr/bin/git")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["rev-parse", "HEAD"])
                .current_dir(&ext_rt)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        assert_ne!(inside_wt_head, ext_rt_head);

        let probe_log = fx.outside.join("leaf_probe_case2.txt");
        let backup_dir = fx.outside.join("leaf_backup_case2");
        let attack_wrapper = fx.outside.join("mid-exec-rt-attack.sh");
        std::fs::write(
            &attack_wrapper,
            format!(
                "#!/bin/sh\n\
                 SHADOW_GD=\"\"\n\
                 PREV=\"\"\n\
                 for a in \"$@\"; do\n\
                   if [ \"$PREV\" = \"--git-dir\" ]; then SHADOW_GD=\"$a\"; fi\n\
                   PREV=\"$a\"\n\
                 done\n\
                 mkdir -p '{backup}'\n\
                 mv '{comm_rt}' '{backup}/comm_rt'\n\
                 ln -s '{ext_rt_dir}' '{comm_rt}'\n\
                 mv '{wt_rt}' '{backup}/wt_rt'\n\
                 ln -s '{ext_rt_dir}' '{wt_rt}'\n\
                 SYMLINKS=$(find \"$SHADOW_GD/../\" -type l | wc -l)\n\
                 LIVE_HEAD=$(/usr/bin/git --git-dir=\"$SHADOW_GD\" rev-parse HEAD 2>/dev/null)\n\
                 printf 'SYMLINKS=%s\\nLIVE_HEAD=%s\\n' \"$SYMLINKS\" \"$LIVE_HEAD\" > '{probe_log}'\n\
                 /usr/bin/git \"$@\"\n\
                 RC=$?\n\
                 rm -f '{comm_rt}' '{wt_rt}'\n\
                 mv '{backup}/comm_rt' '{comm_rt}'\n\
                 mv '{backup}/wt_rt' '{wt_rt}'\n\
                 exit $RC\n",
                backup = backup_dir.display(),
                comm_rt = main_repo.join(".git/reftable").display(),
                wt_rt = wt_gitdir.join("reftable").display(),
                ext_rt_dir = ext_rt.join(".git/reftable").display(),
                probe_log = probe_log.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&attack_wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();

        let git = GitService::new(
            &fx.environment_id,
            &fx.account,
            fx.definitions.clone(),
            Arc::clone(&fx.chat),
        )
        .with_git_binary(attack_wrapper);

        let status_resp = git
            .handle(fx.status_req("git_live_rt_swap_0001", 1), Some(1))
            .await;
        assert!(validate_git_response(&status_resp));
        assert!(status_resp.ok, "status_resp={status_resp:?}");
        let info = status_resp.repo.as_ref().unwrap();
        assert!(info.is_worktree);
        assert_eq!(info.branch.as_deref(), Some("wt-rt"));
        assert_eq!(info.head_oid.as_deref(), Some(inside_wt_head.as_str()));

        let probe_text = std::fs::read_to_string(&probe_log).expect("rt probe log written");
        assert!(
            probe_text.contains("SYMLINKS=0\n"),
            "reftable shadow must contain zero symlinks: {probe_text}"
        );
        assert!(
            probe_text.contains(&format!("LIVE_HEAD={inside_wt_head}\n")),
            "reftable shadow HEAD must match inside snapshot: {probe_text}"
        );
        assert!(!probe_text.contains(&ext_rt_head));
    }
}

#[tokio::test]
async fn hardlinked_objects_pack_loose_and_refs_pointing_outside_root_are_rejected_without_spawning_git()
 {
    // Production-API regression for BLOCKER-2R-C:
    // Any hardlinked file (`st_nlink > 1`) in `objects/pack`, `objects/<fan>`, `refs/heads`,
    // or `reftable/` pointing to an external file outside `allowed_directories` must fail
    // closed with `git_metadata_outside_root` BEFORE `git` is ever spawned.
    for kind in ["pack", "loose", "ref", "reftable"] {
        let fx = DaemonGitFixture::new();
        if kind == "reftable" {
            run_git_setup(
                &fx.workspace,
                &["init", "--ref-format=reftable", "-b", "main"],
            );
        } else {
            run_git_setup(&fx.workspace, &["init", "-b", "main"]);
        }
        std::fs::write(fx.workspace.join("a.txt"), "inside-v1\n").unwrap();
        run_git_setup(&fx.workspace, &["add", "a.txt"]);
        run_git_setup(&fx.workspace, &["commit", "-m", "init"]);
        if kind == "pack" {
            run_git_setup(&fx.workspace, &["gc"]);
        }

        let ext_repo = fx.outside.join(format!("ext-hl-{kind}"));
        std::fs::create_dir_all(&ext_repo).unwrap();
        run_git_setup(&ext_repo, &["init", "-b", "main"]);
        std::fs::write(ext_repo.join("secret.txt"), "EXT_HARDLINK_SECRET\n").unwrap();
        run_git_setup(&ext_repo, &["add", "secret.txt"]);
        run_git_setup(&ext_repo, &["commit", "-m", "ext"]);

        match kind {
            "pack" => {
                run_git_setup(&ext_repo, &["gc"]);
                for entry in std::fs::read_dir(ext_repo.join(".git/objects/pack")).unwrap() {
                    let ep = entry.unwrap().path();
                    if let Some(name) = ep.file_name() {
                        std::fs::hard_link(&ep, fx.workspace.join(".git/objects/pack").join(name))
                            .unwrap();
                    }
                }
            }
            "loose" => {
                let oid_out = Command::new("/usr/bin/git")
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .args(["rev-parse", "HEAD:secret.txt"])
                    .current_dir(&ext_repo)
                    .output()
                    .unwrap();
                assert!(oid_out.status.success());
                let oid = String::from_utf8(oid_out.stdout).unwrap();
                let oid = oid.trim();
                let (fan, rest) = oid.split_at(2);
                let dst_fan = fx.workspace.join(".git/objects").join(fan);
                std::fs::create_dir_all(&dst_fan).unwrap();
                std::fs::hard_link(
                    ext_repo.join(".git/objects").join(fan).join(rest),
                    dst_fan.join(rest),
                )
                .unwrap();
            }
            "ref" => {
                std::fs::hard_link(
                    ext_repo.join(".git/refs/heads/main"),
                    fx.workspace.join(".git/refs/heads/ext-hl"),
                )
                .unwrap();
            }
            "reftable" => {
                std::fs::hard_link(
                    fx.workspace.join(".git/reftable/tables.list"),
                    fx.outside.join("ext-rt-hl-alias"),
                )
                .unwrap();
            }
            _ => unreachable!(),
        }

        let spawn_marker = fx.outside.join(format!("spawned_{kind}.marker"));
        let spy_git = fx.outside.join(format!("spy_git_{kind}.sh"));
        std::fs::write(
            &spy_git,
            format!(
                "#!/bin/sh\necho SPAWNED > '{}'\nexec /usr/bin/git \"$@\"\n",
                spawn_marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&spy_git, std::fs::Permissions::from_mode(0o700)).unwrap();

        let git = GitService::new(
            &fx.environment_id,
            &fx.account,
            fx.definitions.clone(),
            Arc::clone(&fx.chat),
        )
        .with_git_binary(spy_git);

        let resp = git
            .handle(fx.status_req(&format!("git_int_hl_{kind}_1"), 1), Some(1))
            .await;
        assert!(validate_git_response(&resp));
        assert!(!resp.ok, "{kind} hardlink must be rejected: {resp:?}");
        assert_eq!(
            resp.error.as_deref(),
            Some("git_metadata_outside_root"),
            "kind={kind}"
        );
        assert!(
            !spawn_marker.exists(),
            "{kind}: git subprocess must never be spawned when source hardlink is detected"
        );
    }
}

#[test]
fn git_service_succeeds_even_when_stdin_stdout_stderr_fds_are_closed() {
    if let Ok(out_file) = std::env::var("CLOWDER_CLOSED_STDIO_RESULT") {
        // Child mode: initialize Tokio + fixture first, then explicitly close FDs 0, 1, 2
        // right before invoking `GitService::handle` so FDs 0..2 are genuinely unallocated
        // during `resolve_and_validate_repo`, `build_shadow_git_dir`, and `run_git_command`.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcome = rt.block_on(async {
            let fx = DaemonGitFixture::new();
            run_git_setup(&fx.workspace, &["init", "-b", "main"]);
            std::fs::write(fx.workspace.join("a.txt"), "v1\n").unwrap();
            run_git_setup(&fx.workspace, &["add", "a.txt"]);
            run_git_setup(&fx.workspace, &["commit", "-m", "init"]);
            std::fs::write(fx.workspace.join("a.txt"), "v2\n").unwrap();

            // Close FDs 0, 1, 2 immediately before calling GitService so any FD allocator
            // starting at 0 would collide with stdin/stdout/stderr in the spawned child.
            unsafe {
                libc::close(0);
                libc::close(1);
                libc::close(2);
            }
            let stdio_closed = (0..=2).all(|fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1);

            let status = fx
                .git
                .handle(fx.status_req("git_closed_stdio_st_1", 1), Some(1))
                .await;
            let diff = fx
                .git
                .handle(
                    fx.diff_req("git_closed_stdio_df_1", GitDiffScope::Unstaged, "a.txt", 1),
                    Some(1),
                )
                .await;
            (
                stdio_closed,
                status.ok && validate_git_response(&status),
                diff.ok
                    && validate_git_response(&diff)
                    && diff.content.as_deref().is_some_and(|c| c.contains("+v2")),
            )
        });
        let verdict = if outcome == (true, true, true) {
            "OK"
        } else {
            "FAIL"
        };
        let _ = std::fs::write(&out_file, verdict);
        // Exit directly so libtest does not attempt to flush stdout to closed FD 1.
        std::process::exit(if verdict == "OK" { 0 } else { 1 });
    }

    // Parent mode: re-exec this exact test binary in an isolated child process.
    let temp = tempfile::tempdir().unwrap();
    let result_path = temp.path().join("closed_stdio_result.txt");
    let exe = std::env::current_exe().unwrap();
    let output = Command::new(exe)
        .env("CLOWDER_CLOSED_STDIO_RESULT", &result_path)
        .args([
            "--exact",
            "git_service_succeeds_even_when_stdin_stdout_stderr_fds_are_closed",
            "--nocapture",
        ])
        .output()
        .expect("spawn closed-stdio child");
    assert!(
        output.status.success(),
        "closed-stdio child exited {:?}, stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let verdict = std::fs::read_to_string(&result_path).expect("result file written");
    assert_eq!(verdict, "OK");
}

#[tokio::test]
async fn concurrent_workspace_symlink_swap_never_reads_outside_repo_or_runs_evil_config() {
    let fx = DaemonGitFixture::new();
    run_git_setup(&fx.workspace, &["init", "-b", "main"]);
    std::fs::write(fx.workspace.join("a.txt"), "INSIDE_V1\n").unwrap();
    run_git_setup(&fx.workspace, &["add", "a.txt"]);
    run_git_setup(&fx.workspace, &["commit", "-m", "init"]);
    std::fs::write(fx.workspace.join("a.txt"), "INSIDE_V2\n").unwrap();

    let outside_repo = fx.outside.join("concurrent-evil");
    std::fs::create_dir_all(&outside_repo).unwrap();
    run_git_setup(&outside_repo, &["init", "-b", "main"]);
    std::fs::write(outside_repo.join("a.txt"), "OUTSIDE_SECRET_V1\n").unwrap();
    run_git_setup(&outside_repo, &["add", "a.txt"]);
    run_git_setup(&outside_repo, &["commit", "-m", "evil"]);
    std::fs::write(outside_repo.join("a.txt"), "OUTSIDE_SECRET_V2\n").unwrap();

    let marker = fx.outside.join("concurrent_swap.marker");
    let evil_script = fx.outside.join("concurrent_evil.sh");
    std::fs::write(
        &evil_script,
        format!("#!/bin/sh\necho EXEC >> '{}'\ncat\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&evil_script, std::fs::Permissions::from_mode(0o700)).unwrap();
    run_git_setup(
        &outside_repo,
        &["config", "core.fsmonitor", evil_script.to_str().unwrap()],
    );

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let ws = fx.workspace.clone();
    let backup = fx.allowed_dir.join("ws_race_backup");
    let outside_clone = outside_repo.clone();

    let swapper = std::thread::spawn(move || {
        while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
            if std::fs::rename(&ws, &backup).is_ok() {
                let _ = symlink(&outside_clone, &ws);
                std::thread::sleep(Duration::from_micros(200));
                let _ = std::fs::remove_file(&ws);
                let _ = std::fs::rename(&backup, &ws);
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        // Ensure real workspace is restored before thread exit.
        if backup.exists() {
            let _ = std::fs::remove_file(&ws);
            let _ = std::fs::rename(&backup, &ws);
        }
    });

    for idx in 0..40 {
        let resp = fx
            .git
            .handle(
                fx.diff_req(
                    &format!("git_race_iter_{idx:05}"),
                    GitDiffScope::Unstaged,
                    "a.txt",
                    1,
                ),
                Some(1),
            )
            .await;
        assert!(validate_git_response(&resp));
        if resp.ok {
            let body = resp.content.as_deref().unwrap_or("");
            assert!(
                !body.contains("OUTSIDE_SECRET"),
                "iter {idx} leaked outside repo content: {body:?}"
            );
            assert!(body.contains("INSIDE_V2"));
        }
    }

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    swapper.join().unwrap();
    assert!(!marker.exists(), "outside evil config must never execute");
}
