//! Verify a registered checkout. Only the isolated patch turn may install a verified update.
use super::*;
use clowder_protocol::{WorktreePermit, WorktreeProbe, WorktreeVersion};

impl GitService {
    pub async fn inspect_worktree(
        &self,
        local: &WorktreePermit,
        probe: WorktreeProbe,
        generation: Option<u64>,
    ) -> Option<WorktreeVersion> {
        self.verify_probe(local, &probe, generation)?;
        let permit = self.concurrency.try_acquire(&local.session_id)?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let _guard = CancelOnDrop(cancelled.clone());
        let deadline = Instant::now() + self.request_timeout;
        let job = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            inspect(&probe.permit, deadline, &cancelled, None)
        });
        let WorktreeState::Clean(version) = tokio::time::timeout(self.request_timeout, job)
            .await
            .ok()?
            .ok()??
        else {
            return None;
        };
        self.check_session(local)?;
        Some(version)
    }

    pub(crate) fn implementation_thread(
        &self,
        request: &clowder_protocol::DeliveryRequest,
    ) -> Option<String> {
        self.chat
            .implementation_thread(&request.delivery.submit, request.probe.generation)
    }

    pub(crate) fn verify_probe(
        &self,
        local: &WorktreePermit,
        probe: &WorktreeProbe,
        generation: Option<u64>,
    ) -> Option<()> {
        self.verify_identity(local, probe, generation)?;
        self.check_session(local)
    }

    pub(super) fn verify_identity(
        &self,
        local: &WorktreePermit,
        probe: &WorktreeProbe,
        generation: Option<u64>,
    ) -> Option<()> {
        if !local.valid()
            || &probe.permit != local
            || !is_valid_chat_request_id(&probe.request_id)
            || probe.generation == 0
            || generation != Some(probe.generation)
            || self.environment_id != local.environment_id
            || self.paired_system_account != local.system_account
            || current_system_account().ok()? != local.system_account
        {
            return None;
        }
        Some(())
    }

    pub(crate) fn review_identity(
        &self,
        local: &WorktreePermit,
        request: &clowder_protocol::ReviewRequest,
        generation: Option<u64>,
        current: u64,
    ) -> Option<()> {
        let probe = &request.probe;
        if local.session_id != "new"
            || local.repo != probe.repo
            || local.repo_id != probe.repo_id
            || local.branch != probe.branch
            || local.environment_id != probe.target.environment_id
            || local.system_account != probe.target.system_account
            || local.instance_id != probe.target.instance_id
            || !probe.version.valid()
        {
            return None;
        }
        self.verify_identity(
            local,
            &WorktreeProbe {
                request_id: request.request_id.clone(),
                generation: current,
                permit: local.clone(),
            },
            generation,
        )
    }

    pub(crate) fn review_snapshot(
        &self,
        local: &WorktreePermit,
        request: &clowder_protocol::ReviewRequest,
        generation: Option<u64>,
        destination: &Path,
    ) -> Option<()> {
        let probe = &request.probe;
        self.review_identity(local, request, generation, probe.generation)?;
        let _permit = self.concurrency.try_acquire(&local.session_id)?;
        match inspect(
            local,
            Instant::now() + self.request_timeout,
            &AtomicBool::new(false),
            Some(destination),
        )? {
            WorktreeState::Clean(actual) if actual == probe.version => Some(()),
            _ => None,
        }
    }

    fn check_session(&self, local: &WorktreePermit) -> Option<()> {
        let row = self.chat.session_file_binding(&local.session_id).ok()??;
        (row.environment_id == local.environment_id
            && row.instance_id == local.instance_id
            && row.directory == local.directory)
            .then_some(())
    }

    pub(crate) fn matches_project_input(
        &self,
        local: &WorktreePermit,
        probe: &WorktreeProbe,
        generation: Option<u64>,
        expected: &WorktreeVersion,
        destination: Option<&Path>,
    ) -> Option<bool> {
        self.verify_probe(local, probe, generation)?;
        let _permit = self.concurrency.try_acquire(&local.session_id)?;
        let version = inspect(
            local,
            Instant::now() + self.request_timeout,
            &AtomicBool::new(false),
            destination,
        )?;
        self.check_session(local)?;
        Some(matches!(version, WorktreeState::Clean(actual) if actual == *expected))
    }
}

fn inspect(
    p: &WorktreePermit,
    deadline: Instant,
    cancelled: &AtomicBool,
    destination: Option<&Path>,
) -> Option<WorktreeState<WorktreeVersion>> {
    Some(
        match inspect_snapshot(p, deadline, cancelled, destination)? {
            WorktreeState::Clean((version, _)) => WorktreeState::Clean(version),
            WorktreeState::Changed => WorktreeState::Changed,
        },
    )
}

pub(super) fn inspect_snapshot(
    p: &WorktreePermit,
    deadline: Instant,
    cancelled: &AtomicBool,
    destination: Option<&Path>,
) -> Option<WorktreeState<(WorktreeVersion, ValidatedGitRepo)>> {
    let WorktreeState::Clean((repo, project, head_snapshot)) =
        pin_checkout(p, deadline, cancelled)?
    else {
        return Some(WorktreeState::Changed);
    };
    let WorktreeState::Clean((branch, head, tree)) =
        worktree_head(&repo, deadline, cancelled).ok()?
    else {
        return Some(WorktreeState::Changed);
    };
    if branch != p.branch {
        return Some(WorktreeState::Changed);
    }
    let WorktreeState::Clean(manifest) = audit_tree(
        &repo,
        &project,
        &head_snapshot,
        "HEAD",
        deadline,
        cancelled,
        AuditMode::Base(destination),
    )?
    else {
        return Some(WorktreeState::Changed);
    };
    Some(WorktreeState::Clean((
        WorktreeVersion {
            head,
            tree,
            manifest,
        },
        repo,
    )))
}

pub(super) fn pin_checkout(
    p: &WorktreePermit,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Option<WorktreeState<(ValidatedGitRepo, PinnedAllowedRoot, ScannedFileSnapshot)>> {
    pin_with(p, deadline, cancelled, build_shadow_git_dir)
}

pub(super) fn verify_directory(
    permit: &WorktreePermit,
    fd: BorrowedFd<'_>,
    index: usize,
) -> Option<()> {
    let st = fstat_fd(fd).ok()?;
    ((st.st_dev, st.st_ino) == permit.directories[index]
        && st.st_uid == permit.uid
        && (index != 0 || st.st_mode & 0o077 == 0))
        .then_some(())
}

pub(super) fn pin_with<S>(
    p: &WorktreePermit,
    deadline: Instant,
    cancelled: &AtomicBool,
    prepare: PrepareShadow<S>,
) -> Option<WorktreeState<(ValidatedGitRepo<S>, PinnedAllowedRoot, ScannedFileSnapshot)>> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != p.uid {
        return None;
    }
    let pin = |path: &str| PinnedAllowedRoot::open(Path::new(path)).ok();
    let project = pin(&p.project)?;
    let work = pin(&p.directory)?;
    let common = pin(&p.common_dir)?;
    let root = project.canonical_path();
    if root == Path::new("/")
        || !work.canonical_path().starts_with(root)
        || work.canonical_path() == root
        || !common.canonical_path().starts_with(root)
        || common.canonical_path() == root
    {
        return None;
    }
    for (dir, index) in [(&project, 0), (&work, 1), (&common, 3)] {
        verify_directory(p, dir.fd(), index)?;
    }
    let repo = resolve_with(
        work.canonical_path(),
        std::slice::from_ref(&work),
        std::slice::from_ref(&common),
        deadline,
        cancelled,
        prepare,
    )
    .ok()?;
    if repo.commondir_canonical != common.canonical_path()
        || (!repo.is_worktree && repo.gitdir_canonical != work.canonical_path().join(".git"))
    {
        return None;
    }
    verify_directory(p, repo.gitdir_fd.as_fd(), 2)?;
    let (reference, head_snapshot, _, _) =
        read_pointer_line_snapshot(repo.gitdir_fd.as_fd(), "HEAD", repo.gitdir_dev).ok()?;
    if reference != format!("ref: refs/heads/{}", p.branch) {
        return Some(WorktreeState::Changed);
    }
    let ScannedFileSnapshot::Present { sha256, .. } = &repo.commondir_config else {
        return None;
    };
    if p.config_sha256 != format!("{:x}", sha2::digest::Output::<Sha256>::from(*sha256))
        || repo.is_worktree && !matches!(repo.gitdir_config, ScannedFileSnapshot::Absent)
        || !matches!(repo.gitdir_worktree_config, ScannedFileSnapshot::Absent)
        || !matches!(repo.commondir_worktree_config, ScannedFileSnapshot::Absent)
    {
        return None;
    }
    Some(WorktreeState::Clean((repo, project, head_snapshot)))
}

pub(super) enum AuditMode<'a> {
    Base(Option<&'a Path>),
    Patched(&'a HashMap<String, (String, String)>),
}

pub(super) fn audit_tree(
    repo: &ValidatedGitRepo,
    project: &PinnedAllowedRoot,
    head_snapshot: &ScannedFileSnapshot,
    tree: &str,
    deadline: Instant,
    cancelled: &AtomicBool,
    mode: AuditMode<'_>,
) -> Option<WorktreeState<String>> {
    let listing = run_git_command(
        Path::new(DEFAULT_GIT_BINARY),
        repo,
        &["ls-tree", "-rz", tree].map(OsString::from),
        MAX_STATUS_STDOUT_BYTES,
        deadline,
        cancelled,
        #[cfg(test)]
        None,
    )
    .ok()?;
    if listing.truncated_output || listing.exit_code != Some(0) {
        return None;
    }
    let mut audit = Audit {
        remaining: MAX_SHADOW_TOTAL_BYTES as usize,
        count: 0,
        mode,
        deadline,
        expected: HashMap::new(),
        digest: Sha256::new(),
    };
    for entry in listing.stdout.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        let (info, path) = std::str::from_utf8(entry).ok()?.split_once('\t')?;
        if audit.expected.insert(path, info).is_some() {
            return None;
        }
    }
    if let WorktreeState::Changed = audit.walk(repo.workspace_fd.as_fd(), "", 0)? {
        return Some(WorktreeState::Changed);
    }
    repo.reverify_before_exec(cancelled).ok()?;
    verify_file_snapshot(
        repo.gitdir_fd.as_fd(),
        "HEAD",
        repo.gitdir_dev,
        MAX_POINTER_FILE_BYTES,
        head_snapshot,
        GitOpError::InvalidGitMetadata,
    )
    .ok()?;
    project.verify_unchanged().ok()?;
    if !audit.expected.is_empty() {
        return Some(WorktreeState::Changed);
    }
    if Instant::now() >= deadline {
        return None;
    }
    Some(WorktreeState::Clean(format!(
        "{:x}",
        audit.digest.finalize()
    )))
}

// Status may hide changes behind index flags or conversions. Walk the actual
// directory, comparing raw blob IDs and modes with HEAD, including ignored paths.
struct Audit<'a> {
    mode: AuditMode<'a>,
    remaining: usize,
    count: usize,
    deadline: Instant,
    expected: HashMap<&'a str, &'a str>,
    digest: Sha256,
}

impl Audit<'_> {
    fn walk(
        &mut self,
        dir: BorrowedFd<'_>,
        prefix: &str,
        depth: usize,
    ) -> Option<WorktreeState<()>> {
        let st = fstat_fd(dir).ok()?;
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd())).ok()? {
            self.count += 1;
            if self.count > MAX_SHADOW_FILES || depth > 32 || Instant::now() >= self.deadline {
                return None;
            }
            entries.push(entry.ok()?.file_name().into_string().ok()?);
        }
        if entries.is_empty() {
            return Some(WorktreeState::Changed);
        }
        entries.sort_unstable();
        for name in entries {
            if depth == 0 && name == ".git" {
                continue;
            }
            if Instant::now() >= self.deadline {
                return None;
            }
            let path = format!("{prefix}{name}");
            let name = CString::new(name).ok()?;
            let before = fstatat_nofollow(dir, &name).ok()?;
            let invalid = GitOpError::InvalidDirectory;
            if before.st_mode & libc::S_IFMT == libc::S_IFDIR {
                let (sub, _) = openat_dir_same_dev(dir, &name, st.st_dev, invalid).ok()?;
                if let AuditMode::Base(Some(root)) = self.mode {
                    std::fs::create_dir(root.join(&path)).ok()?;
                }
                if let WorktreeState::Changed =
                    self.walk(sub.as_fd(), &format!("{path}/"), depth + 1)?
                {
                    return Some(WorktreeState::Changed);
                }
            } else {
                let Some(info) = self.expected.remove(path.as_str()) else {
                    return Some(WorktreeState::Changed);
                };
                let (file, bytes, meta) = openat_reg_read_bounded_keep_fd(
                    dir,
                    &name,
                    st.st_dev,
                    self.remaining,
                    invalid,
                    invalid,
                )
                .ok()?;
                let after = fstat_fd(file.as_fd()).ok()?;
                if before.st_ino != meta.st_ino
                    || before.st_ctime != after.st_ctime
                    || before.st_ctime_nsec != after.st_ctime_nsec
                    || after.st_size != bytes.len() as i64
                {
                    return None;
                }
                self.remaining = self.remaining.checked_sub(bytes.len())?;
                let mode = if meta.st_mode & 0o100 != 0 {
                    "100755"
                } else {
                    "100644"
                };
                let Some(oid) = info.strip_prefix(mode) else {
                    return Some(WorktreeState::Changed);
                };
                let oid = oid.strip_prefix(" blob ")?;
                // Only a previously installed byte-for-byte result can stand
                // in for its original blob when checking the baseline manifest.
                let bytes = if let AuditMode::Patched(changes) = self.mode
                    && let Some((base, expected)) = changes.get(&path)
                {
                    if bytes != expected.as_bytes() {
                        return Some(WorktreeState::Changed);
                    }
                    base.as_bytes()
                } else {
                    bytes.as_slice()
                };
                let header = format!("blob {}\0", bytes.len());
                let blob = match oid.len() {
                    40 => format!(
                        "{:x}",
                        sha1::Sha1::new()
                            .chain_update(header)
                            .chain_update(bytes)
                            .finalize()
                    ),
                    64 => format!(
                        "{:x}",
                        Sha256::new()
                            .chain_update(header)
                            .chain_update(bytes)
                            .finalize()
                    ),
                    _ => return None,
                };
                if oid != blob {
                    return Some(WorktreeState::Changed);
                }
                if let AuditMode::Base(Some(root)) = self.mode {
                    use std::io::Write;
                    use std::os::unix::fs::PermissionsExt;
                    // Never take over an entry that appeared during publication.
                    let mut file = std::fs::File::create_new(root.join(&path)).ok()?;
                    file.write_all(bytes).ok()?;
                    file.set_permissions(std::fs::Permissions::from_mode(meta.st_mode & 0o777))
                        .ok()?;
                }
                self.digest.update(path);
                self.digest.update([0]);
                self.digest.update(meta.st_mode.to_le_bytes());
                self.digest.update(Sha256::digest(bytes));
            }
        }
        Some(WorktreeState::Clean(()))
    }
}

impl GitService {
    pub async fn inspect_development(
        &self,
        local: &WorktreePermit,
        scope: &clowder_protocol::DevelopmentScope,
        request: clowder_protocol::DevelopmentProbe,
        generation: Option<u64>,
    ) -> Option<WorktreeVersion> {
        let probe = request.probe;
        let session = &probe.permit.session_id;
        let mut expected = local.clone();
        expected.session_id.clone_from(session);
        if local.session_id != "new"
            || !scope.valid()
            || request.scope != *scope
            || request.authority == 0
            || !clowder_protocol::development_root(session)
            || !self.chat.development_available(session, &local.instance_id)
        {
            return None;
        }
        self.verify_identity(&expected, &probe, generation)?;
        let slot = self.concurrency.try_acquire(&local.session_id)?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let _guard = CancelOnDrop(cancelled.clone());
        let deadline = Instant::now() + self.request_timeout;
        let job = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let WorktreeState::Clean((version, repo)) =
                inspect_snapshot(&expected, deadline, &cancelled, None)?
            else {
                return None;
            };
            for file in request.scope.files {
                verify_source(repo.workspace_fd.as_fd(), &file, expected.uid)?;
            }
            repo.reverify_before_exec(&cancelled).ok()?;
            Some(version)
        });
        let version = tokio::time::timeout(self.request_timeout, job)
            .await
            .ok()?
            .ok()??;
        self.chat
            .development_available(session, &local.instance_id)
            .then_some(version)
    }
}

// The clean-tree audit has already matched the full checkout to tracked blobs.
// The approved subset must also exist and contain only unshared source files.
fn verify_source(dir: BorrowedFd<'_>, file: &str, uid: u32) -> Option<()> {
    let dev = fstat_fd(dir).ok()?.st_dev;
    if let Some((first, rest)) = file.split_once('/') {
        let name = CString::new(first).ok()?;
        let (child, _) = openat_dir_same_dev(dir, &name, dev, GitOpError::InvalidDirectory).ok()?;
        return verify_source(child.as_fd(), rest, uid);
    }
    let st = fstatat_nofollow(dir, &CString::new(file).ok()?).ok()?;
    (st.st_dev == dev
        && st.st_uid == uid
        && st.st_nlink == 1
        && st.st_mode & libc::S_IFMT == libc::S_IFREG
        && st.st_mode & 0o7111 == 0)
        .then_some(())
}

/// The model sees only a disposable copy. Keep the original Git bytes for
/// re-auditing HEAD and the last installed bytes for subsequent approvals.
pub(crate) struct PatchWorkspace {
    permit: WorktreePermit,
    files: Vec<String>,
    version: WorktreeVersion,
    index: String,
    changes: HashMap<String, (String, String)>,
    timeout: Duration,
}

impl GitService {
    pub(crate) fn patch_workspace(
        &self,
        target: &clowder_protocol::DevelopmentProbe,
        base: &WorktreeVersion,
        copy: &Path,
    ) -> Option<PatchWorkspace> {
        let p = &target.probe.permit;
        let deadline = Instant::now() + self.request_timeout;
        let WorktreeState::Clean((version, repo)) =
            inspect_snapshot(p, deadline, &AtomicBool::new(false), Some(copy))?
        else {
            return None;
        };
        let index = super::commit::git(&repo, &["ls-files", "--stage", "-v", "-z"], deadline)?;
        (version == *base).then(|| PatchWorkspace {
            permit: p.clone(),
            files: target.scope.files.clone(),
            version,
            index,
            changes: HashMap::new(),
            timeout: self.request_timeout,
        })
    }
}

impl PatchWorkspace {
    pub(crate) fn verify(&self) -> Option<()> {
        let cancel = AtomicBool::new(false);
        let deadline = Instant::now() + self.timeout;
        let WorktreeState::Clean((repo, project, head)) =
            pin_checkout(&self.permit, deadline, &cancel)?
        else {
            return None;
        };
        let run = |args: &[&str]| super::commit::git(&repo, args, deadline);
        if run(&["symbolic-ref", "HEAD"])?.trim_end()
            != format!("refs/heads/{}", self.permit.branch)
            || run(&["rev-parse", "--verify", "HEAD"])?.trim_end() != self.version.head
            || run(&["rev-parse", "HEAD^{tree}"])?.trim_end() != self.version.tree
            || run(&["ls-files", "--stage", "-v", "-z"])? != self.index
            || !self.files.iter().all(|path| {
                verify_source(repo.workspace_fd.as_fd(), path, self.permit.uid).is_some()
            })
        {
            return None;
        }
        let WorktreeState::Clean(manifest) = audit_tree(
            &repo,
            &project,
            &head,
            "HEAD",
            deadline,
            &cancel,
            AuditMode::Patched(&self.changes),
        )?
        else {
            return None;
        };
        (manifest == self.version.manifest).then_some(())
    }

    pub(crate) fn source(&self, path: &str) -> Option<(OwnedFd, String)> {
        if !self.files.iter().any(|f| f == path) {
            return None;
        }
        let root = PinnedAllowedRoot::open(Path::new(&self.permit.directory)).ok()?;
        let st = fstat_fd(root.fd()).ok()?;
        if (st.st_dev, st.st_ino) != self.permit.directories[1] {
            return None;
        }
        let mut dir = root.fd().try_clone_to_owned().ok()?;
        let mut parts = path.split('/').peekable();
        let invalid = GitOpError::InvalidDirectory;
        while let Some(part) = parts.next() {
            let name = CString::new(part).ok()?;
            if parts.peek().is_some() {
                dir = openat_dir_same_dev(dir.as_fd(), &name, st.st_dev, invalid)
                    .ok()?
                    .0;
            } else {
                let (file, data, meta) = openat_reg_read_bounded_keep_fd(
                    dir.as_fd(),
                    &name,
                    st.st_dev,
                    65536,
                    invalid,
                    invalid,
                )
                .ok()?;
                if meta.st_uid != self.permit.uid || meta.st_mode & 0o7111 != 0 {
                    return None;
                }
                return Some((file, String::from_utf8(data).ok()?));
            }
        }
        None
    }

    pub(crate) fn checked_source(
        &self,
        path: &str,
        expected: &OwnedFd,
        content: &str,
    ) -> Option<String> {
        let (fd, bytes) = self.source(path)?;
        let id = |f: &OwnedFd| fstat_fd(f.as_fd()).ok().map(|s| (s.st_dev, s.st_ino));
        (id(&fd)? == id(expected)? && bytes == content).then_some(bytes)
    }

    pub(crate) fn install(
        &mut self,
        path: &str,
        expected: &OwnedFd,
        before: &str,
        after: &str,
        live: &impl Fn() -> bool,
    ) -> Option<String> {
        use std::io::Write;
        self.verify()?;
        self.checked_source(path, expected, before)?;
        // Reopen the validated handle, never the path supplied by the tool.
        let mut writer = std::fs::OpenOptions::new()
            .write(true)
            .open(format!("/proc/self/fd/{}", expected.as_raw_fd()))
            .ok()?;
        if !live() {
            return None;
        }
        writer.write_all(after.as_bytes()).ok()?;
        writer.set_len(after.len() as u64).ok()?;
        writer.sync_all().ok()?;
        self.changes
            .entry(path.into())
            .or_insert_with(|| (before.into(), String::new()))
            .1 = after.into();
        self.verify()?;
        self.checked_source(path, expected, after)
    }
}
