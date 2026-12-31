//! Remove only entries from a fully audited, private task checkout. No Git
//! process operates on the live paths, and there is no recursive delete.
use super::*;
use clowder_protocol::{
    ReleaseAction, ReleaseReply, ReleaseRequest, ReleaseStatus, TaskWorktreePermit, WorktreeAction,
    WorktreePermit,
};
use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt;
use tokio::sync::watch;

impl GitService {
    pub fn release_worktree(
        &self,
        local: &WorktreePermit,
        grant: &TaskWorktreePermit,
        request: ReleaseRequest,
        generation: Option<u64>,
        state: &Path,
        cancel: watch::Receiver<bool>,
    ) -> ReleaseReply {
        let mut reply = ReleaseReply {
            request,
            bytes: None,
            status: ReleaseStatus::Unknown,
        };
        let request = &reply.request;
        let creation = &request.creation;
        let probe = &creation.probe;
        let session = &probe.permit.session_id;
        let mut expected = local.clone();
        expected.session_id.clone_from(session);
        let valid = || {
            self.verify_identity(&expected, probe, generation).is_some()
                && self.chat.development_available(session, &local.instance_id)
                && !*cancel.borrow()
                && cancel.has_changed().is_ok()
        };
        let Some(origin) = &creation.intent else {
            return reply;
        };
        if creation.action != WorktreeAction::Lookup
            || &creation.grant != grant
            || !grant.valid_for(local)
            || !clowder_protocol::development_root(session)
            || !valid()
            || !matches!(request.action, ReleaseAction::Lookup(_))
                && probe.generation != origin.generation
        {
            return reply;
        }
        let Some((_, name)) = grant.target(local.repo_id, creation.number) else {
            return reply;
        };
        let Some(_slot) = self.concurrency.try_acquire(session) else {
            return reply;
        };
        let p = create::destination(local, &name, request.worktree, request.git_dir);
        let deadline = Instant::now() + self.request_timeout;
        let observed = crate::checks::project::release_worktree(request, state, || {
            let work = PinnedAllowedRoot::open(Path::new(&p.directory)).ok()?;
            binding::verify_directory(&p, work.fd(), 1)?;
            let mut budget = Budget {
                deadline,
                uid: p.uid,
                device: p.directories[0].0,
                count: 0,
                bytes: 0,
            };
            let dir = Path::new(&p.common_dir).join("worktrees").join(&name);
            let admin = PinnedAllowedRoot::open(&dir).ok()?;
            binding::verify_directory(&p, admin.fd(), 2)?;
            // Take stamps before inspecting the index and contents. The final
            // pass must see precisely the entries that Git and the audit saw.
            let files = Plan::read(work.fd(), &mut budget, 0)?;
            let bytes = Some(budget.bytes);
            let changed = Some((ReleaseStatus::Changed, bytes));
            let metadata = Plan::read(admin.fd(), &mut budget, 0)?;
            let cancel = AtomicBool::new(false);
            let Some(WorktreeState::Clean((version, repo))) =
                binding::inspect_snapshot(&p, deadline, &cancel, None)
            else {
                return changed;
            };
            if !repo.is_worktree
                || repo.gitdir_canonical != dir
                || version.head != grant.base
                    && commit::git(&repo, &["rev-list", "--parents", "-1", "HEAD"], deadline)?
                        .trim_end()
                        != format!("{} {}", version.head, grant.base)
                || !commit::git(
                    &repo,
                    &["for-each-ref", "--format=%(refname)", "refs/replace"],
                    deadline,
                )?
                .is_empty()
            {
                return changed;
            }
            if metadata.entries.len() != 4
                || metadata.entries.iter().any(|e| {
                    e.child.is_some()
                        || !matches!(e.name.as_str(), "HEAD" | "index" | "gitdir" | "commondir")
                })
            {
                return changed;
            }
            let project = PinnedAllowedRoot::open(Path::new(&p.project)).ok()?;
            binding::verify_directory(&p, project.fd(), 0)?;
            let (parent, _) = openat_dir_same_dev(
                repo.commondir_fd.as_fd(),
                c"worktrees",
                repo.commondir_dev,
                GitOpError::InvalidGitMetadata,
            )
            .ok()?;
            #[cfg(test)]
            let processes = &self.proc_root;
            #[cfg(not(test))]
            let processes = Path::new("/proc");
            if !idle(processes, &repo, p.uid, deadline)? {
                return Some((ReleaseStatus::Busy, bytes));
            }
            if !exclusive_checkout(&repo, &p, &version.head, deadline)? {
                return changed;
            }
            files.verify()?;
            metadata.verify()?;
            project.verify_unchanged().ok()?;
            repo.reverify_before_exec(&cancel).ok()?;
            if !valid() || Instant::now() >= deadline {
                return None;
            }
            match &request.action {
                ReleaseAction::Inspect => Some((ReleaseStatus::Clean(version), bytes)),
                ReleaseAction::Remove(intent) if version == intent.version => {
                    files.remove(project.fd(), &name)?;
                    metadata.remove(parent.as_fd(), &name)?;
                    Some((ReleaseStatus::Removed, None))
                }
                _ => None,
            }
        });
        if let Some((status, bytes)) = observed
            && valid()
        {
            reply.status = status;
            reply.bytes = bytes;
        }
        reply
    }
}

// The managed files backend publishes a direct loose ref. A symbolic alias,
// branch lock, duplicate checkout or another registration keeps the tree.
fn exclusive_checkout(
    repo: &ValidatedGitRepo,
    p: &WorktreePermit,
    head: &str,
    deadline: Instant,
) -> Option<bool> {
    let open = |dir: BorrowedFd<'_>, name: &CStr| {
        openat_dir_same_dev(
            dir,
            name,
            repo.commondir_dev,
            GitOpError::InvalidGitMetadata,
        )
        .ok()
        .map(|v| v.0)
    };
    let refs = open(repo.commondir_fd.as_fd(), c"refs")?;
    let heads = open(refs.as_fd(), c"heads")?;
    let (oid, _, _, _) =
        read_pointer_line_snapshot(heads.as_fd(), &p.branch, repo.commondir_dev).ok()?;
    Some(oid == head && create::exclusive(repo, p, &p.branch, deadline, true)?)
}

struct Budget {
    deadline: Instant,
    device: u64,
    uid: u32,
    count: usize,
    bytes: u64,
}

struct Plan {
    dir: OwnedFd,
    stamp: Metadata,
    entries: Vec<Entry>,
}
struct Entry {
    name: String,
    stamp: Metadata,
    child: Option<Plan>,
}

fn fd_path(fd: BorrowedFd<'_>) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

fn same(stamp: &Metadata, path: &Path) -> Option<()> {
    let now = fs::symlink_metadata(path).ok()?;
    (stamp.dev() == now.dev()
        && stamp.ino() == now.ino()
        && stamp.ctime() == now.ctime()
        && stamp.ctime_nsec() == now.ctime_nsec())
    .then_some(())
}

impl Plan {
    fn read(fd: BorrowedFd<'_>, budget: &mut Budget, depth: usize) -> Option<Self> {
        let root = fd_path(fd);
        let stamp = fs::metadata(&root).ok()?;
        let mut entries = Vec::new();
        for item in fs::read_dir(&root).ok()? {
            budget.count += 1;
            if budget.count > MAX_SHADOW_FILES || depth > 32 || Instant::now() >= budget.deadline {
                return None;
            }
            let item = item.ok()?;
            let name = item.file_name().into_string().ok()?;
            let meta = fs::symlink_metadata(item.path()).ok()?;
            if meta.uid() != budget.uid || meta.dev() != budget.device {
                return None;
            }
            let child = if meta.is_dir() {
                let key = CString::new(name.as_str()).ok()?;
                let (sub, _) =
                    openat_dir_same_dev(fd, &key, budget.device, GitOpError::InvalidDirectory)
                        .ok()?;
                Some(Self::read(sub.as_fd(), budget, depth + 1)?)
            } else if meta.is_file() && meta.nlink() == 1 {
                budget.bytes = budget.bytes.checked_add(meta.len())?;
                None
            } else {
                return None;
            };
            entries.push(Entry {
                name,
                stamp: meta,
                child,
            });
        }
        Some(Self {
            dir: fd.try_clone_to_owned().ok()?,
            stamp,
            entries,
        })
    }
    fn verify(&self) -> Option<()> {
        let root = fd_path(self.dir.as_fd());
        let now = fs::metadata(&root).ok()?;
        if now.ctime() != self.stamp.ctime() || now.ctime_nsec() != self.stamp.ctime_nsec() {
            return None;
        }
        for entry in &self.entries {
            same(&entry.stamp, &root.join(&entry.name))?;
            if let Some(sub) = &entry.child {
                sub.verify()?
            }
        }
        Some(())
    }
    fn remove(&self, parent: BorrowedFd<'_>, name: &str) -> Option<()> {
        let path = fd_path(parent).join(name);
        same(&self.stamp, &path)?;
        let root = fd_path(self.dir.as_fd());
        for entry in &self.entries {
            let file = root.join(&entry.name);
            if let Some(sub) = &entry.child {
                sub.remove(self.dir.as_fd(), &entry.name)?;
            } else {
                same(&entry.stamp, &file)?;
                fs::remove_file(file).ok()?;
            }
        }
        let now = fs::symlink_metadata(&path).ok()?;
        if now.dev() != self.stamp.dev() || now.ino() != self.stamp.ino() {
            return None;
        }
        fs::remove_dir(path).ok()
    }
}

// The deployment must isolate this UID and PID/mount namespace. Observe just
// the paths that can keep this checkout (including its private gitdir) busy.
// A vanished descriptor, an unreadable process or a truncated scan is unknown.
fn idle(processes: &Path, repo: &ValidatedGitRepo, uid: u32, deadline: Instant) -> Option<bool> {
    use std::io::Read;
    let inside = |path: &Path| {
        path.starts_with(&repo.workspace_canonical) || path.starts_with(&repo.gitdir_canonical)
    };
    let busy = |path: PathBuf| Some(inside(&fs::read_link(path).ok()?));
    if inside(&std::env::current_dir().ok()?) {
        return Some(false);
    }
    let mut count = 0;
    let mut left = 16 * 1024 * 1024u64;
    for item in fs::read_dir(processes).ok()? {
        let item = item.ok()?;
        let Ok(pid) = item.file_name().to_str()?.parse::<u32>() else {
            continue;
        };
        count += 1;
        if count > MAX_SHADOW_FILES || Instant::now() >= deadline {
            return None;
        }
        if pid == std::process::id() || item.metadata().ok()?.uid() != uid {
            continue;
        }
        let root = item.path();
        if busy(root.join("cwd"))? || busy(root.join("root"))? || busy(root.join("exe"))? {
            return Some(false);
        }
        if fs::read_link(root.join("ns/mnt")).ok()? != fs::read_link("/proc/self/ns/mnt").ok()? {
            return None;
        }
        for thread in fs::read_dir(root.join("task")).ok()? {
            count += 1;
            if count > MAX_SHADOW_FILES || Instant::now() >= deadline {
                return None;
            }
            let task = thread.ok()?.path();
            if busy(task.join("cwd"))? {
                return Some(false);
            }
            for fd in fs::read_dir(task.join("fd")).ok()? {
                count += 1;
                if count > MAX_SHADOW_FILES || Instant::now() >= deadline {
                    return None;
                }
                if busy(fd.ok()?.path())? {
                    return Some(false);
                }
            }
        }
        let mut maps = String::new();
        fs::File::open(root.join("maps"))
            .ok()?
            .take(left)
            .read_to_string(&mut maps)
            .ok()?;
        left = left.checked_sub(maps.len() as u64)?;
        if left == 0 {
            return None;
        }
        for line in maps.lines() {
            if let Some(index) = line.find('/')
                && inside(Path::new(&line[index..]))
            {
                return Some(false);
            }
        }
    }
    Some(true)
}
