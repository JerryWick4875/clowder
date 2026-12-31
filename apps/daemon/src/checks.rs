//! Local Linux check receipts. Only trusted, pre-authorized callers may open a
//! runner, never the wire, a model or a candidate process. No deployment entry.

pub(crate) mod project;
mod summary;
use crate::files::PinnedAllowedRoot;
use crate::targets::current_system_account;
use clowder_protocol::FileSessionBinding;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Instant, SystemTime};

#[cfg(test)]
mod tests;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Unverified,
    Storage,
    Reserved,
}

impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self {
        Self::Storage
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub branch: String,
    pub head: String,
    pub tree: String,
    common: PathBuf,
    // Device and inode of the worktree, gitdir, and common dir, respectively.
    directories: [(u64, u64); 3],
    uid: u32,
    justfile: Option<RecipeInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manifest: Option<String>,
}

// Git may normalize working-tree encodings and ignores most permission bits.
// Bind the actual recipe input, including changes made and reverted during a run.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RecipeInput {
    digest: [u8; 32],
    mode: u32,
    inode: u64,
    changed: (i64, i64),
}

impl RecipeInput {
    fn read(work: &PinnedAllowedRoot, file: &File) -> Result<Self, Error> {
        let stat = || file.metadata().map_err(|_| Error::Unverified);
        let meta = stat()?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.dev() != work.dev()
            || meta.len() > clowder_protocol::FILE_READ_MAX_BYTES as u64
        {
            return Err(Error::Unverified);
        }
        let mut bytes = vec![0; meta.len() as usize];
        file.read_exact_at(&mut bytes, 0)
            .map_err(|_| Error::Unverified)?;
        let changed = (meta.ctime(), meta.ctime_nsec());
        let after = stat()?;
        if changed != (after.ctime(), after.ctime_nsec())
            || meta.len() != after.len()
            || meta.mode() != after.mode()
        {
            return Err(Error::Unverified);
        }
        Ok(Self {
            digest: Sha256::digest(bytes).into(),
            mode: meta.mode(),
            inode: meta.ino(),
            changed,
        })
    }
}

fn pin(path: &Path) -> Result<PinnedAllowedRoot, Error> {
    PinnedAllowedRoot::open(path).map_err(|_| Error::Unverified)
}

fn directory(root: &PinnedAllowedRoot) -> Result<File, Error> {
    root.fd()
        .try_clone_to_owned()
        .map(File::from)
        .map_err(|_| Error::Unverified)
}

impl Candidate {
    /// Capture a dedicated, committed input before approving the check.
    pub fn inspect(work: &Path, common: &Path) -> Result<Self, Error> {
        Ok(Self::read(&pin(work)?, common)?.0)
    }

    fn read(work: &PinnedAllowedRoot, common: &Path) -> Result<(Self, File), Error> {
        let root = pin(common)?;
        let (branch, head, tree, gitdir) =
            crate::git::check_candidate(work, &root).map_err(|_| Error::Unverified)?;
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let identity = |dir: &PinnedAllowedRoot| {
            dir.verify_unchanged().map_err(|_| Error::Unverified)?;
            let meta = directory(dir)?.metadata().map_err(|_| Error::Unverified)?;
            if meta.uid() != uid {
                return Err(Error::Unverified);
            }
            Ok((meta.dev(), meta.ino()))
        };
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(format!("/proc/self/fd/{}/justfile", work.fd().as_raw_fd()))
            .map_err(|_| Error::Unverified)?;
        let justfile = RecipeInput::read(work, &file)?;
        Ok((
            Self {
                justfile: Some(justfile),
                manifest: None,
                branch,
                head,
                tree,
                common: common.to_owned(),
                uid,
                directories: [identity(work)?, identity(&pin(&gitdir)?)?, identity(&root)?],
            },
            file,
        ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Recipe {
    JustfileV1,
    ProjectV1,
    CommitV1,
    PushV1,
    WorktreeV1,
    ReleaseV1,
    #[cfg(test)]
    QuietV1,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub operation_id: String,
    pub task_id: String,
    pub attempt_id: String,
    pub revision: u64,
    pub authorization_revision: u64,
    pub binding: FileSessionBinding,
    pub candidate: Candidate,
    pub recipe: Recipe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Waiter {
    Exited(i32),
    Disconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Starting,
    Running,
    Exited(i32),
    NeedsVerification,
    NotRun,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub check: Check,
    pub registered_ms: u64,
    pub started_ms: Option<u64>,
    pub ended_ms: Option<u64>,
    pub elapsed_ms: Option<u64>,
    pub pid: Option<u32>,
    pub outcome: Outcome,
    pub signal: Option<i32>,
    pub exit_code: Option<i32>,
    pub waiter: Option<(u64, Waiter)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<clowder_protocol::CheckReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<clowder_protocol::CommitReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push: Option<clowder_protocol::PushReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation: Option<clowder_protocol::WorktreeResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) birthmarks: Option<[SystemTime; 3]>,
}

impl std::fmt::Debug for Check {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Check(<redacted>)")
    }
}

pub(crate) fn now() -> u64 {
    SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_millis() as u64
}

struct Lease(File);

impl Drop for Lease {
    fn drop(&mut self) {
        // A concurrent fork can hold another reference until exec, even
        // with CLOEXEC. Explicitly unlock after the last observer is gone.
        if self.0.unlock().is_err() {
            eprintln!("无法主动释放本地检查锁，等待系统关闭文件描述符。");
        }
    }
}

struct Journal {
    db: Connection,
    // If the final write failed, the durable reservation still exists but
    // its last snapshot no longer proves that the observer is running.
    unconfirmed: Option<Receipt>,
}

pub struct LocalChecks {
    journal: Mutex<Journal>,
    approved: Check,
    _lease: Lease,
}

impl LocalChecks {
    /// One private, stable state directory per execution slot, outside all
    /// candidate roots. The caller supplies the independently approved action.
    pub fn open(state: &Path, approved: &Check) -> Result<Self, Error> {
        let work = Path::new(&approved.binding.root);
        let lease = directory(&pin(state)?)?;
        let meta = lease.metadata().map_err(|_| Error::Storage)?;
        let binding = &approved.binding;
        let names = [
            &approved.task_id,
            &approved.attempt_id,
            &binding.account,
            &binding.session_id,
            &binding.instance_id,
            &binding.environment_id,
        ];
        if names.into_iter().any(|name| {
            name.trim().is_empty() || name.len() > 128 || name.chars().any(char::is_control)
        }) || !clowder_protocol::is_valid_chat_request_id(&approved.operation_id)
            || binding.connection_generation == 0
            || approved.revision == 0
            || approved.authorization_revision == 0
            || !work.is_absolute()
            || work.starts_with(state)
            || approved.candidate.common.starts_with(state)
            || meta.uid() != approved.candidate.uid
            || meta.mode() & 0o077 != 0
            || state.starts_with(work)
            || state.starts_with(&approved.candidate.common)
            || current_system_account().ok().as_ref() != Some(&approved.binding.system_account)
        {
            return Err(Error::Unverified);
        }
        lease.try_lock().map_err(|_| Error::Reserved)?;
        let lease = Lease(lease);
        let db = Connection::open_with_flags(
            state.join("checks.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS checks(
            account TEXT, operation TEXT, task TEXT, revision INTEGER,
            receipt TEXT NOT NULL, reserved INTEGER NOT NULL, waiter TEXT,
            PRIMARY KEY(account, operation), UNIQUE(account, task, revision)
        );
        UPDATE checks SET receipt=json_set(receipt, '$.outcome', 'NeedsVerification')
        WHERE reserved=1",
        )?;
        Ok(Self {
            journal: Mutex::new(Journal {
                db,
                unconfirmed: None,
            }),
            approved: approved.clone(),
            _lease: lease,
        })
    }

    fn journal(&self) -> Result<std::sync::MutexGuard<'_, Journal>, Error> {
        self.journal.lock().map_err(|_| Error::Storage)
    }

    fn find(&self, journal: &Journal) -> Result<Option<Receipt>, Error> {
        let check = &self.approved;
        let pair = journal
            .db
            .query_row(
                "SELECT receipt,waiter FROM checks WHERE account=?1 AND operation=?2",
                params![check.binding.account, check.operation_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        let Some((raw, waiter)) = pair else {
            return Ok(None);
        };
        let mut receipt: Receipt = serde_json::from_str(&raw).map_err(|_| Error::Storage)?;
        if &receipt.check != check {
            return Err(Error::Unverified);
        }
        if let Some(unknown) = &journal.unconfirmed {
            receipt = unknown.clone();
        }
        receipt.waiter = waiter
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(|_| Error::Storage)?;
        Ok(Some(receipt))
    }

    pub fn lookup(&self, check: &Check) -> Result<Option<Receipt>, Error> {
        if check != &self.approved {
            return Ok(None);
        }
        self.find(&*self.journal()?)
    }

    /// The first waiter event is evidence only. Never change the execution or release its slot.
    pub fn waiter_left(&self, check: &Check, event: Waiter) -> Result<(), Error> {
        if check != &self.approved {
            return Err(Error::Unverified);
        }
        let journal = self.journal()?;
        let current = self.find(&journal)?.ok_or(Error::Unverified)?;
        if let Some((_, previous)) = current.waiter {
            return if previous == event {
                Ok(())
            } else {
                Err(Error::Unverified)
            };
        }
        journal.db.execute(
            "UPDATE checks SET waiter=?1 WHERE account=?2 AND operation=?3 AND waiter IS NULL",
            params![
                serde_json::to_string(&(now(), event)).map_err(|_| Error::Storage)?,
                check.binding.account,
                check.operation_id
            ],
        )?;
        Ok(())
    }

    fn store(&self, receipt: &Receipt) -> Result<(), Error> {
        let mut journal = self.journal()?;
        let updated = journal.db.execute(
            "UPDATE checks SET receipt=?1,reserved=?2 WHERE account=?3 AND operation=?4",
            params![
                serde_json::to_string(receipt).map_err(|_| Error::Storage)?,
                !matches!(receipt.outcome, Outcome::Exited(_) | Outcome::NotRun),
                self.approved.binding.account,
                self.approved.operation_id
            ],
        );
        if !matches!(updated, Ok(1)) {
            let mut unknown = receipt.clone();
            unknown.outcome = Outcome::NeedsVerification;
            journal.unconfirmed = Some(unknown);
            return Err(Error::Storage);
        }
        journal.unconfirmed = None;
        Ok(())
    }

    /// Blocking observer. Run on a dedicated thread independent of the waiter.
    pub fn run(&self, check: &Check) -> Result<Receipt, Error> {
        if matches!(
            check.recipe,
            Recipe::ProjectV1
                | Recipe::CommitV1
                | Recipe::PushV1
                | Recipe::WorktreeV1
                | Recipe::ReleaseV1
        ) {
            return Err(Error::Unverified);
        }
        self.run_with(check, |receipt| self.observe(receipt))
    }

    fn run_with(
        &self,
        check: &Check,
        observe: impl FnOnce(&mut Receipt) -> Result<(), Error>,
    ) -> Result<Receipt, Error> {
        if check != &self.approved {
            return Err(Error::Unverified);
        }
        let mut receipt = Receipt {
            check: check.clone(),
            registered_ms: now(),
            started_ms: None,
            ended_ms: None,
            elapsed_ms: None,
            pid: None,
            signal: None,
            exit_code: None,
            waiter: None,
            project: None,
            commit: None,
            push: None,
            creation: None,
            birthmarks: None,
            outcome: Outcome::Starting,
        };
        {
            let journal = self.journal()?;
            if let Some(previous) = self.find(&journal)? {
                return Ok(previous);
            }
            if journal.db.execute(
                "INSERT OR IGNORE INTO checks SELECT ?1,?2,?3,?4,?5,1,NULL
                WHERE NOT EXISTS (SELECT 1 FROM checks WHERE reserved=1 OR (account=?1 AND task=?3 AND revision>=?4))",
                params![
                    check.binding.account,
                    check.operation_id,
                    check.task_id,
                    i64::try_from(check.revision).map_err(|_| Error::Unverified)?,
                    serde_json::to_string(&receipt).map_err(|_| Error::Storage)?
                ],
            )? != 1
            {
                return Err(Error::Reserved);
            }
        }
        if observe(&mut receipt).is_err() {
            receipt.outcome = Outcome::NeedsVerification;
        }
        self.store(&receipt)?;
        self.lookup(check)?.ok_or(Error::Storage)
    }

    fn observe(&self, receipt: &mut Receipt) -> Result<(), Error> {
        let check = &self.approved;
        let work = pin(Path::new(&check.binding.root))?;
        let verify = || {
            let (candidate, file) = Candidate::read(&work, &check.candidate.common)?;
            if candidate != check.candidate {
                return Err(Error::Unverified);
            }
            Ok(file)
        };
        let input = verify()?;
        let directory = format!("/proc/self/fd/{}", work.fd().as_raw_fd());
        let mut cmd = match check.recipe {
            Recipe::ProjectV1
            | Recipe::CommitV1
            | Recipe::PushV1
            | Recipe::WorktreeV1
            | Recipe::ReleaseV1 => {
                return Err(Error::Unverified);
            }
            #[cfg(test)]
            Recipe::QuietV1 => {
                let mut cmd = Command::new("/usr/bin/sleep");
                cmd.arg("185").stdin(Stdio::null());
                cmd
            }
            Recipe::JustfileV1 => {
                let mut cmd = Command::new("/usr/bin/test");
                cmd.args(["-s", "/proc/self/fd/0"])
                    .stdin(input.try_clone().map_err(|_| Error::Unverified)?);
                cmd
            }
        };
        cmd.env_clear()
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .current_dir(directory)
            .process_group(0);
        let owner = std::process::id() as libc::pid_t;
        // SAFETY: the child only performs Linux syscalls on integer arguments.
        // Do not inherit unrelated FDs. Kill this single-process recipe if the
        // observer dies, including the race between fork and prctl.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0
                    || libc::syscall(
                        libc::SYS_close_range,
                        3u32,
                        u32::MAX,
                        libc::CLOSE_RANGE_CLOEXEC,
                    ) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != owner {
                    return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
                }
                Ok(())
            });
        }
        let start = Instant::now();
        let mut child = cmd.spawn().map_err(|_| Error::Unverified)?;
        receipt.started_ms = Some(now());
        receipt.pid = Some(child.id());
        receipt.outcome = Outcome::Running;
        let saved = self.store(receipt);
        let status = child.wait().map_err(|_| Error::Unverified)?;
        receipt.ended_ms = Some(now());
        receipt.elapsed_ms = Some(start.elapsed().as_millis() as u64);
        receipt.signal = status.signal();
        receipt.exit_code = status.code();
        saved?;
        // Check both the original descriptor and the current directory entry.
        if RecipeInput::read(&work, &input)?
            != check.candidate.justfile.clone().ok_or(Error::Unverified)?
        {
            return Err(Error::Unverified);
        }
        verify()?;
        receipt.outcome = Outcome::Exited(status.code().ok_or(Error::Unverified)?);
        Ok(())
    }
}
