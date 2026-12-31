//! Never run candidate hooks against the registered checkout or its metadata.
use super::*;
use crate::checks::{
    now,
    project::{inner_code, record_commit, sandbox_base},
};
use clowder_protocol::{CommitReply, CommitReport, CommitRequest, CommitResult};
use tokio::sync::watch;

use clowder_protocol::{CommitPermit, CommitPlan, CommitTarget, WorktreePermit};
use std::fs;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

impl GitService {
    pub fn preview_commit(
        &self,
        local: &WorktreePermit,
        permit: &CommitPermit,
        target: &CommitTarget,
        generation: Option<u64>,
    ) -> Option<CommitPlan> {
        self.verify_probe(local, &target.probe, generation)?;
        if &target.permit != permit {
            return None;
        }
        let _slot = self.concurrency.try_acquire(&local.session_id)?;
        let (plan, _) = prepare(target, None, Instant::now() + self.request_timeout)?;
        self.verify_probe(local, &target.probe, generation)?;
        Some(plan)
    }
}

pub(super) fn git(repo: &ValidatedGitRepo, args: &[&str], deadline: Instant) -> Option<String> {
    let args = std::iter::once("--no-replace-objects")
        .chain(args.iter().copied())
        .map(OsString::from)
        .collect::<Vec<_>>();
    let result = run_git_command(
        Path::new(DEFAULT_GIT_BINARY),
        repo,
        &args,
        MAX_STATUS_STDOUT_BYTES,
        deadline,
        &AtomicBool::new(false),
        #[cfg(test)]
        None,
    )
    .ok()?;
    if result.exit_code != Some(0) || result.truncated_output {
        return None;
    }
    String::from_utf8(result.stdout).ok()
}

fn hooks(repo: &ValidatedGitRepo, permit: &CommitPermit, copy: Option<&Path>) -> Option<()> {
    let invalid = GitOpError::InvalidGitMetadata;
    let (dir, _) = openat_dir_same_dev(
        repo.commondir_fd.as_fd(),
        c"hooks",
        repo.commondir_dev,
        invalid,
    )
    .ok()?;
    let mut count = 0;
    for (i, file) in fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))
        .ok()?
        .enumerate()
    {
        if i >= 100 {
            return None;
        }
        let name = file.ok()?.file_name().into_string().ok()?;
        if name.ends_with(".sample") || name == "pre-push" {
            continue;
        }
        let expected = match name.as_str() {
            "pre-commit" => &permit.pre_commit,
            "commit-msg" => &permit.commit_msg,
            _ => return None,
        };
        let (_, bytes, meta) = openat_reg_read_bounded_keep_fd(
            dir.as_fd(),
            &CString::new(name.as_str()).ok()?,
            repo.commondir_dev,
            65536,
            invalid,
            invalid,
        )
        .ok()?;
        if meta.st_mode & 0o100 == 0 || sha256_hex(&bytes) != *expected {
            return None;
        }
        if let Some(root) = copy {
            let path = root.join(name);
            fs::write(&path, bytes).ok()?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o500)).ok()?;
        }
        count += 1;
    }
    (count == 2).then_some(())
}

fn prepare(
    target: &CommitTarget,
    copy: Option<&Path>,
    deadline: Instant,
) -> Option<(CommitPlan, ValidatedGitRepo)> {
    let p = &target.probe.permit;
    let cancel = AtomicBool::new(false);
    if !target.permit.valid()
        || !target.base.valid()
        || !target
            .head
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        || target.head.len() != target.base.head.len()
    {
        return None;
    }
    let WorktreeState::Clean((repo, project, head)) = binding::pin_checkout(p, deadline, &cancel)?
    else {
        return None;
    };
    let run = |args: &[&str]| git(&repo, args, deadline);
    let branch = format!("refs/heads/{}", p.branch);
    run(&["check-ref-format", &branch])?;
    // No replace refs, public branch copies, linked reftables or an ongoing
    // Git operation. Only an ordinary, directly addressed local head is eligible.
    let refs = run(&[
        "for-each-ref",
        "--format=%(refname)",
        "refs/replace",
        "refs/remotes",
    ])?;
    if refs.lines().any(|r| {
        r.starts_with("refs/replace/")
            || r.strip_prefix("refs/remotes/")
                .and_then(|v| v.split_once('/'))
                .is_some_and(|(_, name)| name == p.branch)
    }) || run(&["symbolic-ref", "HEAD"])?.trim_end() != branch
        || run(&["rev-parse", "--verify", "HEAD"])?.trim_end() != target.head
        || run(&[
            "rev-parse",
            "--verify",
            &format!("{}^{{tree}}", target.base.head),
        ])?
        .trim_end()
            != target.base.tree
        || target.head != target.base.head
            && run(&["rev-list", "--parents", "-1", "HEAD"])?.trim_end()
                != format!("{} {}", target.head, target.base.head)
        || [
            "index.lock",
            "MERGE_HEAD",
            "REVERT_HEAD",
            "CHERRY_PICK_HEAD",
            "rebase-merge",
            "rebase-apply",
            "sequencer",
        ]
        .iter()
        .any(|name| repo.gitdir_canonical.join(name).try_exists().ok() != Some(false))
        || repo.commondir_canonical.join("reftable").exists()
    {
        return None;
    }
    // A loose ref takes precedence, even when an older packed entry matches.
    // Only on absence ask Git for the exact direct ref in the private snapshot.
    match fs::read_to_string(repo.shadow.path.join(&branch)) {
        Ok(value) if value.trim_end() == target.head => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let entry = run(&[
                "for-each-ref",
                "--format=%(refname)%00%(objectname)%00%(symref)",
                &branch,
            ])?;
            if entry != format!("{branch}\0{}\0\n", target.head) {
                return None;
            }
        }
        _ => return None,
    }
    hooks(
        &repo,
        &target.permit,
        copy.map(|c| c.join("hooks")).as_deref(),
    )?;
    let indexed = run(&["ls-files", "--stage", "-v", "-z"])?;
    if !indexed
        .split_terminator('\0')
        .all(|s| s.starts_with("H 100644 ") || s.starts_with("H 100755 "))
    {
        return None;
    }
    // Both ordinary and linked files-backend checkouts use a flat shadow.
    let path = repo.shadow.path.join("index");
    let original = fs::read(&path).ok()?;
    let index = sha256_hex(&original);
    // write-tree can only write into the private snapshot.
    let tree = run(&["write-tree"])?.trim_end().to_owned();
    // Do not let Git's cache-tree extension refer to private objects on publication.
    fs::remove_file(&path).ok()?;
    fs::write(&path, original).ok()?;
    if tree == run(&["rev-parse", "HEAD^{tree}"])?.trim_end() {
        return None;
    }
    let diff = run(&[
        "diff",
        "--name-status",
        "-z",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        &target.base.head,
        &tree,
        "--",
    ])?;
    let mut fields = diff.split_terminator('\0');
    let mut changes = Vec::new();
    for path in &target.permit.files {
        changes.push(fields.next()?.to_owned());
        if fields.next()? != path {
            return None;
        }
    }
    if fields.next().is_some() {
        return None;
    }
    let WorktreeState::Clean(manifest) = binding::audit_tree(
        &repo,
        &project,
        &head,
        &tree,
        deadline,
        &cancel,
        binding::AuditMode::Base(copy.map(|c| c.join("work")).as_deref()),
    )?
    else {
        return None;
    };
    let plan = CommitPlan {
        tree,
        index,
        manifest,
        changes,
    };
    plan.valid_for(target).then_some((plan, repo))
}

// update-ref locks the live loose branch, but reads packed-refs from the
// shadow. Keep Git from replacing the packed table between snapshot and CAS.
struct PackedRefsLock<'a> {
    common: BorrowedFd<'a>,
    file: Option<fs::File>,
}

impl<'a> PackedRefsLock<'a> {
    fn path(common: BorrowedFd<'_>) -> PathBuf {
        PathBuf::from(format!(
            "/proc/self/fd/{}/packed-refs.lock",
            common.as_raw_fd()
        ))
    }

    fn acquire(common: BorrowedFd<'a>) -> Option<Self> {
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(Self::path(common))
            .ok()?;
        Some(Self {
            common,
            file: Some(file),
        })
    }

    fn release(&mut self) -> Option<()> {
        let file = self.file.take()?;
        let own = fstat_fd(file.as_fd()).ok()?;
        let live = fstatat_nofollow(self.common, c"packed-refs.lock").ok()?;
        if (live.st_dev, live.st_ino, live.st_nlink, live.st_size) != (own.st_dev, own.st_ino, 1, 0)
        {
            return None;
        }
        fs::remove_file(Self::path(self.common)).ok()
    }
}

impl Drop for PackedRefsLock<'_> {
    fn drop(&mut self) {
        if self.file.is_some() && self.release().is_none() {
            eprintln!("无法释放本地 Git 引用锁，请保留现场核对。");
        }
    }
}

impl GitService {
    pub fn commit_request(
        &self,
        local: &WorktreePermit,
        permit: &CommitPermit,
        request: CommitRequest,
        generation: Option<u64>,
        state: &Path,
        cancel: watch::Receiver<bool>,
    ) -> CommitReply {
        let mut reply = CommitReply {
            request,
            preview: None,
            report: None,
        };
        let target = &reply.request.target;
        let Some(intent) = &reply.request.intent else {
            reply.preview = self.preview_commit(local, permit, target, generation);
            return reply;
        };
        let valid = || {
            self.verify_probe(local, &target.probe, generation)
                .is_some()
                && !*cancel.borrow()
                && cancel.has_changed().is_ok()
        };
        if &target.permit != permit
            || &intent.permit != permit
            || intent.head != target.head
            || !intent.plan.valid_for(target)
            || !clowder_protocol::valid_commit_subject(&intent.message)
            || !valid()
        {
            return reply;
        }
        reply.report = record_commit(&reply.request, state, |copy| {
            let _slot = self.concurrency.try_acquire(&local.session_id)?;
            let runtime = state.join("check-root");
            let root = PinnedAllowedRoot::open(&runtime).ok()?;
            let deadline = || Instant::now() + self.request_timeout;
            let mut report = CommitReport {
                started_ms: now(),
                ended_ms: now(),
                exit_code: None,
                head: None,
                parent: None,
                tree: None,
                result: CommitResult::Changed,
            };
            fs::create_dir(copy.join("hooks")).ok()?;
            fs::create_dir(copy.join("work")).ok()?;
            let Some((plan, repo)) = prepare(target, Some(copy), deadline()) else {
                return Some(report);
            };
            if plan != intent.plan || !valid() {
                return Some(report);
            }
            let time = report.started_ms / 1000;
            let ident = format!("Clowder Trial <trial@example.invalid> {time} +0000");
            let raw = format!(
                "tree {}\nparent {}\nauthor {ident}\ncommitter {ident}\n\n{}\n",
                plan.tree, target.base.head, intent.message
            );
            fs::write(copy.join("object"), &raw).ok()?;
            let object = format!("commit {}\0{raw}", raw.len());
            let oid = if target.head.len() == 40 {
                format!("{:x}", sha1::Sha1::digest(object))
            } else {
                sha256_hex(object.as_bytes())
            };
            root.verify_unchanged().ok()?;
            let code = isolated(&runtime, copy, |cmd| {
                cmd.arg("--ro-bind")
                    .arg(&repo.shadow.path)
                    .arg("/source")
                    .args([
                        "--setenv",
                        "GIT_DIR",
                        "/tmp/meta",
                        "--setenv",
                        "GIT_AUTHOR_DATE",
                        &format!("@{time} +0000"),
                        "--setenv",
                        "GIT_COMMITTER_DATE",
                        &format!("@{time} +0000"),
                        "--",
                        "/usr/bin/sh",
                        "-ec",
                        COMMIT,
                        "commit",
                        &oid,
                        &intent.message,
                    ]);
                if target.head != target.base.head {
                    cmd.args(["--amend", "--reset-author"]);
                }
            })?;
            report.exit_code = Some(code);
            report.ended_ms = now();
            if code != 0 {
                report.result = CommitResult::Rejected;
                return Some(report);
            }
            repo.reverify_before_exec(&AtomicBool::new(false)).ok()?;
            if !valid() {
                return Some(report);
            }
            let Some(mut packed) = PackedRefsLock::acquire(repo.commondir_fd.as_fd()) else {
                return Some(report);
            };
            // Discard all sandbox state. Rebuild the verified object in a fresh
            // snapshot and expose only the object store and local heads for CAS.
            let Some((again, fresh)) = prepare(target, None, deadline()) else {
                return Some(report);
            };
            if again != plan || !valid() {
                return Some(report);
            }
            repo.reverify_before_exec(&AtomicBool::new(false)).ok()?;
            root.verify_unchanged().ok()?;
            let open = |dir: BorrowedFd<'_>, name: &CStr| {
                openat_dir_same_dev(
                    dir,
                    name,
                    fresh.commondir_dev,
                    GitOpError::InvalidGitMetadata,
                )
                .ok()
                .map(|pair| pair.0)
            };
            let objects = open(fresh.commondir_fd.as_fd(), c"objects")?;
            let refs = open(fresh.commondir_fd.as_fd(), c"refs")?;
            let heads = open(refs.as_fd(), c"heads")?;
            let mounts = [
                (objects.as_raw_fd(), "/meta/objects"),
                (heads.as_raw_fd(), "/meta/refs/heads"),
            ];
            fresh.reverify_before_exec(&AtomicBool::new(false)).ok()?;
            let exit = isolated(&runtime, copy, |cmd| {
                cmd.arg("--bind")
                    .arg(&fresh.shadow.path)
                    .arg("/meta")
                    .arg("--ro-bind")
                    .arg(copy.join("object"))
                    .arg("/object");
                for (fd, path) in mounts {
                    cmd.arg("--bind-fd").arg(fd.to_string()).arg(path);
                }
                // SAFETY: after sandbox_base marks every extra FD close-on-exec,
                // pass only the two pinned directories to bwrap's bind-fd setup.
                unsafe {
                    cmd.pre_exec(move || {
                        for (fd, _) in mounts {
                            if libc::fcntl(fd, libc::F_SETFD, 0) != 0 {
                                return Err(std::io::Error::last_os_error());
                            }
                        }
                        Ok(())
                    });
                }
                cmd.args([
                    "--setenv",
                    "GIT_DIR",
                    "/meta",
                    "--",
                    "/usr/bin/sh",
                    "-ec",
                    PUBLISH,
                    "publish",
                    &oid,
                    &plan.tree,
                    &format!("refs/heads/{}", local.branch),
                    &target.head,
                ]);
            })?;
            packed.release()?;
            if exit != 0 {
                return None;
            }
            let end = deadline();
            let WorktreeState::Clean((actual, post)) =
                binding::inspect_snapshot(local, end, &AtomicBool::new(false), None)?
            else {
                return None;
            };
            let parents = git(&post, &["rev-list", "--parents", "-1", "HEAD"], end)?;
            if actual.head != oid
                || actual.tree != plan.tree
                || actual.manifest != plan.manifest
                || parents.trim_end() != format!("{oid} {}", target.base.head)
                || !valid()
            {
                return None;
            }
            report.result = CommitResult::Committed;
            report.head = Some(actual.head);
            report.tree = Some(actual.tree);
            report.parent = Some(target.base.head.clone());
            report.ended_ms = now();
            Some(report)
        });
        reply
    }
}

fn isolated(runtime: &Path, copy: &Path, configure: impl FnOnce(&mut Command)) -> Option<i32> {
    let (events, observer) = std::io::pipe().ok()?;
    let mut cmd = sandbox_base(runtime, &copy.join("work"), observer.as_raw_fd());
    cmd.arg("--ro-bind")
        .arg(copy.join("hooks"))
        .arg("/hooks")
        .args([
            "--setenv",
            "GIT_CONFIG_NOSYSTEM",
            "1",
            "--setenv",
            "GIT_CONFIG_GLOBAL",
            "/dev/null",
            "--setenv",
            "GIT_NO_REPLACE_OBJECTS",
            "1",
            "--setenv",
            "GIT_WORK_TREE",
            "/work",
            "--setenv",
            "GIT_CONFIG_COUNT",
            "1",
            "--setenv",
            "GIT_CONFIG_KEY_0",
            "core.hooksPath",
            "--setenv",
            "GIT_CONFIG_VALUE_0",
            "/hooks",
            "--setenv",
            "GIT_AUTHOR_NAME",
            "Clowder Trial",
            "--setenv",
            "GIT_COMMITTER_NAME",
            "Clowder Trial",
            "--setenv",
            "GIT_AUTHOR_EMAIL",
            "trial@example.invalid",
            "--setenv",
            "GIT_COMMITTER_EMAIL",
            "trial@example.invalid",
        ]);
    configure(&mut cmd);
    let mut child = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    drop(observer);
    let status = child.wait().ok()?;
    inner_code(events).filter(|code| status.code() == Some(*code))
}

// Only the private tmpfs is writable by the original hooks. Never consume
// hook output or accept an object ID selected by the candidate.
const COMMIT: &str = r#"
cp -R /source /tmp/meta
oid=$1
message=$2
shift 2
git commit --cleanup=verbatim -m "$message" "$@"
test "$(git rev-parse --verify HEAD)" = "$oid" || exit 126
"#;

const PUBLISH: &str = r#"
test "$(git write-tree)" = "$2"
test "$(git hash-object -w -t commit /object)" = "$1"
git update-ref --no-deref "$3" "$1" "$4"
"#;
