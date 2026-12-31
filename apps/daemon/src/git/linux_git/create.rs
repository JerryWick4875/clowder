//! Produce Git metadata in the private snapshot. No repository configuration,
//! candidate hook or checkout conversion is allowed to run on the live path.
use super::*;
use clowder_protocol::{
    TaskWorktreePermit, WorktreeAction, WorktreeObservation, WorktreePermit, WorktreeReply,
    WorktreeRequest, WorktreeResult, WorktreeVersion,
};
use std::fs;
use std::io::Write;
use tokio::sync::watch;

impl GitService {
    pub fn task_worktree(
        &self,
        local: &WorktreePermit,
        grant: &TaskWorktreePermit,
        request: WorktreeRequest,
        generation: Option<u64>,
        state: &Path,
        cancel: watch::Receiver<bool>,
    ) -> WorktreeReply {
        let mut reply = WorktreeReply {
            request,
            preview: None,
            result: None,
            observed: None,
        };
        let request = &reply.request;
        let p = &request.probe.permit;
        let mut expected = local.clone();
        expected.session_id.clone_from(&p.session_id);
        let valid = || {
            self.verify_identity(&expected, &request.probe, generation)
                .is_some()
                && self
                    .chat
                    .development_available(&p.session_id, &p.instance_id)
                && !*cancel.borrow()
                && cancel.has_changed().is_ok()
        };
        let Some((_, name)) = grant.target(p.repo_id, request.number) else {
            return reply;
        };
        if !grant.valid_for(local)
            || grant != &request.grant
            || !clowder_protocol::development_root(&p.session_id)
            || !valid()
        {
            return reply;
        }
        let Some(_slot) = self.concurrency.try_acquire(&p.session_id) else {
            return reply;
        };
        let deadline = Instant::now() + self.request_timeout;
        let source = || {
            let (version, repo) = clean(p, deadline, None)?;
            (version.head == grant.base && vacant(&repo, p, &name, deadline)?)
                .then_some((version, repo))
        };
        if request.action == WorktreeAction::Inspect && request.intent.is_none() {
            reply.preview = source().filter(|_| valid()).map(|pair| pair.0);
            return reply;
        }
        let Some(intent) = &request.intent else {
            return reply;
        };
        if !intent.base.valid()
            || intent.base.head != grant.base
            || request.action == WorktreeAction::Create
                && intent.generation != request.probe.generation
            || ![&intent.operation_id, &intent.task_id, &intent.attempt_id]
                .into_iter()
                .all(|s| is_valid_chat_request_id(s))
        {
            return reply;
        }
        let result = crate::checks::project::record_worktree(request, state, |starting| {
            let Some((version, repo)) = source() else {
                return Some(WorktreeResult::Conflict);
            };
            if intent.base != version || !valid() {
                return Some(WorktreeResult::Conflict);
            }
            let shadow = &repo.shadow.path;
            let checkout = shadow.join(&name);
            commit::git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "--no-checkout",
                    "-b",
                    &name,
                    checkout.to_str()?,
                    &version.head,
                ],
                deadline,
            )?;
            fs::remove_file(shadow.join("index")).ok()?;
            commit::git(&repo, &["read-tree", &version.head], deadline)?;
            let (again, _) = source()?;
            if version != again || !valid() {
                return Some(WorktreeResult::Conflict);
            }
            repo.reverify_before_exec(&AtomicBool::new(false)).ok()?;
            starting()?;
            publish(p, &repo, &version, &name, deadline)
        });
        // Replays and recovery reads must still match the original inodes.
        reply.result = result.filter(|r| {
            if !valid() {
                return false;
            }
            if let WorktreeResult::Created { worktree, git_dir } = r {
                let actual = destination(p, &name, *worktree, *git_dir);
                return clean(&actual, deadline, None)
                    .is_some_and(|(version, _)| version == intent.base)
                    && valid();
            }
            true
        });
        if reply.result == Some(WorktreeResult::Partial) {
            reply.observed = observe(p, &name, &intent.base, deadline).filter(|_| valid());
        }
        reply
    }
}

fn observe(
    p: &WorktreePermit,
    name: &str,
    base: &WorktreeVersion,
    deadline: Instant,
) -> Option<WorktreeObservation> {
    let (seen, repo) = clean(p, deadline, None)?;
    if &seen != base {
        return None;
    }
    let directory = |path: &Path| match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
        Ok(s) if s.is_dir() => Some(true),
        _ => None,
    };
    let parent = repo.commondir_canonical.join("worktrees");
    let branch = format!("refs/heads/{name}");
    let observed = WorktreeObservation {
        directory: directory(&Path::new(&p.project).join(name))?,
        metadata: directory(&parent)? && directory(&parent.join(name))?,
        branch: commit::git(
            &repo,
            &["for-each-ref", "--format=%(refname) %(objectname)", &branch],
            deadline,
        )?
        .trim_end()
            == format!("{branch} {}", base.head),
    };
    Some(observed)
}

fn clean(
    p: &WorktreePermit,
    deadline: Instant,
    copy: Option<&Path>,
) -> Option<(WorktreeVersion, ValidatedGitRepo)> {
    let WorktreeState::Clean(pair) =
        binding::inspect_snapshot(p, deadline, &AtomicBool::new(false), copy)?
    else {
        return None;
    };
    Some(pair)
}

pub(super) fn destination(
    source: &WorktreePermit,
    name: &str,
    worktree: (u64, u64),
    git_dir: (u64, u64),
) -> WorktreePermit {
    let mut result = source.clone();
    result.branch = name.to_owned();
    result.directory = format!("{}/{name}", source.project);
    result.directories[1] = worktree;
    result.directories[2] = git_dir;
    result
}

fn absent(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

fn vacant(
    repo: &ValidatedGitRepo,
    p: &WorktreePermit,
    name: &str,
    deadline: Instant,
) -> Option<bool> {
    let branch = format!("refs/heads/{name}");
    let common = &repo.commondir_canonical;
    let path = Path::new(&p.project).join(name);

    if read_pointer_line_snapshot(repo.commondir_fd.as_fd(), "HEAD", repo.commondir_dev)
        .ok()?
        .0
        == format!("ref: {branch}")
        || !absent(&path)
        || !absent(&common.join(&branch))
        || !absent(&common.join(format!("{branch}.lock")))
        || !absent(&common.join("reftable"))
        || !commit::git(
            repo,
            &[
                "for-each-ref",
                "--format=%(refname)",
                &branch,
                "refs/replace",
            ],
            deadline,
        )?
        .is_empty()
    {
        return Some(false);
    }
    exclusive(repo, p, name, deadline, false)
}

pub(super) fn exclusive(
    repo: &ValidatedGitRepo,
    p: &WorktreePermit,
    name: &str,
    deadline: Instant,
    owned: bool,
) -> Option<bool> {
    let branch = format!("refs/heads/{name}");
    let path = Path::new(&p.project).join(name);
    let metadata = repo.commondir_canonical.join("worktrees");
    if owned
        && (read_pointer_line_snapshot(repo.commondir_fd.as_fd(), "HEAD", repo.commondir_dev)
            .ok()?
            .0
            == format!("ref: {branch}")
            || !absent(&repo.commondir_canonical.join(format!("{branch}.lock"))))
    {
        return Some(false);
    }
    if !absent(&metadata) {
        let pinned = PinnedAllowedRoot::open(&metadata).ok()?;
        for (i, entry) in fs::read_dir(&metadata).ok()?.enumerate() {
            let dir = entry.ok()?.path();
            if i >= 256 || Instant::now() >= deadline {
                return Some(false);
            }
            if dir == metadata.join(name) {
                if owned {
                    continue;
                }
                return Some(false);
            }
            let root = PinnedAllowedRoot::open(&dir).ok()?;
            let line = |key| {
                read_pointer_line_snapshot(root.fd(), key, repo.commondir_dev)
                    .ok()
                    .map(|v| v.0)
            };
            // A locked checkout may be offline. Its backlink is relative to
            // this metadata directory, whose name survives worktree moves.
            let backlink = lexical_resolve_path(&dir, &line("gitdir")?).ok()?;
            if !backlink.ends_with(".git")
                || backlink == path.join(".git")
                || line("HEAD")? == format!("ref: {branch}")
            {
                return Some(false);
            }
        }
        pinned.verify_unchanged().ok()?;
    }
    Some(true)
}

fn write_new(path: &Path, bytes: &[u8]) -> Option<()> {
    let mut file = fs::File::create_new(path).ok()?;
    file.write_all(bytes).ok()?;
    file.sync_all().ok()
}

fn publish(
    p: &WorktreePermit,
    repo: &ValidatedGitRepo,
    version: &WorktreeVersion,
    name: &str,
    deadline: Instant,
) -> Option<WorktreeResult> {
    let shadow = &repo.shadow.path;
    let git = shadow.join("worktrees").join(name);
    let head = fs::read(git.join("HEAD")).ok()?;
    let branch = fs::read(shadow.join("refs/heads").join(name)).ok()?;
    if head != format!("ref: refs/heads/{name}\n").as_bytes()
        || branch != format!("{}\n", version.head).as_bytes()
    {
        return None;
    }
    let project = PinnedAllowedRoot::open(Path::new(&p.project)).ok()?;
    let st = fstat_fd(project.fd()).ok()?;
    if (st.st_dev, st.st_ino) != p.directories[0] {
        return None;
    }
    let fd_path = |fd: BorrowedFd<'_>| PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()));
    let open = |dir: BorrowedFd<'_>, key: &CStr| {
        openat_dir_same_dev(dir, key, repo.commondir_dev, GitOpError::InvalidDirectory)
            .ok()
            .map(|v| v.0)
    };
    let common = repo.commondir_fd.as_fd();
    let refs = open(common, c"refs")?;
    let heads = open(refs.as_fd(), c"heads")?;
    let parent = fd_path(common).join("worktrees");
    if absent(&parent) {
        fs::create_dir(&parent).ok()?;
    }
    let worktrees = open(common, c"worktrees")?;
    let work = fd_path(project.fd()).join(name);
    let meta = fd_path(worktrees.as_fd()).join(name);
    fs::create_dir(&work).ok()?;
    fs::create_dir(&meta).ok()?;
    let key = CString::new(name).ok()?;
    let work = open(project.fd(), &key)?;
    let meta = open(worktrees.as_fd(), &key)?;
    let identity = |dir: &OwnedFd| fstat_fd(dir.as_fd()).ok().map(|s| (s.st_dev, s.st_ino));
    let worktree = identity(&work)?;
    let git_dir = identity(&meta)?;
    let dest = destination(p, name, worktree, git_dir);
    let work = fd_path(work.as_fd());
    let meta = fd_path(meta.as_fd());
    let (seen, _) = clean(p, deadline, Some(&work))?;
    if &seen != version {
        return None;
    }
    write_new(
        &work.join(".git"),
        format!("gitdir: {}/worktrees/{name}\n", p.common_dir).as_bytes(),
    )?;
    write_new(&meta.join("HEAD"), &head)?;
    write_new(&meta.join("index"), &fs::read(shadow.join("index")).ok()?)?;
    write_new(
        &meta.join("gitdir"),
        format!("{}/.git\n", dest.directory).as_bytes(),
    )?;
    write_new(&meta.join("commondir"), b"../..\n")?;
    write_new(&fd_path(heads.as_fd()).join(name), &branch)?;
    let (actual, _) = clean(&dest, deadline, None)?;
    (&actual == version).then_some(WorktreeResult::Created { worktree, git_dir })
}
