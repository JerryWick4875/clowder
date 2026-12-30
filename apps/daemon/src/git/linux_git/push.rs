//! The publisher sees the private Git snapshot and a dedicated local bare
//! store. Only the independent hook sandbox sees candidate working files.
use super::*;
use crate::checks::{
    now,
    project::{inner_code, record_push, sandbox_base},
};
use clowder_protocol::{
    PushAction, PushPermit, PushRemote, PushReply, PushReport, PushRequest, PushResult,
    WorktreePermit,
};
use std::fs;
use std::io::{Write, pipe};
use std::os::unix::fs::PermissionsExt;
use tokio::sync::watch;

impl GitService {
    pub fn push_request(
        &self,
        local: &WorktreePermit,
        permit: &PushPermit,
        request: PushRequest,
        generation: Option<u64>,
        state: &Path,
        cancel: watch::Receiver<bool>,
    ) -> PushReply {
        let mut reply = PushReply {
            request,
            observed: None,
            report: None,
        };
        let request = &reply.request;
        let intent = &request.intent;
        let valid = || {
            self.verify_probe(local, &request.probe, generation)
                .is_some()
                && !*cancel.borrow()
                && cancel.has_changed().is_ok()
        };
        if !valid()
            || !intent.valid()
            || &intent.permit != permit
            || !permit.valid_for(&local.branch)
            || state.starts_with(&local.project)
            || Path::new(&local.project).starts_with(state)
        {
            return reply;
        }
        let read = || Remote::open(state, local, permit);
        if request.action == PushAction::Lookup {
            reply.report = record_push(request, state, |_| None);
            reply.observed = read().map(|r| r.tip);
            return reply;
        }
        if request.probe.request_id != intent.operation_id
            || request.probe.generation != intent.generation
        {
            return reply;
        }
        let Some(_slot) = self.concurrency.try_acquire(&local.session_id) else {
            return reply;
        };
        let prepare = || snapshot(request, Instant::now() + self.request_timeout, None);
        if request.action == PushAction::Inspect {
            if prepare().is_some() && valid() {
                reply.observed = read().map(|r| r.tip);
            }
            return reply;
        }
        reply.report = record_push(request, state, |copy| {
            let started_ms = now();
            let remote = read()?;
            let runtime = PinnedAllowedRoot::open(&state.join("check-root")).ok()?;
            fs::create_dir(copy.join("work")).ok()?;
            fs::create_dir(copy.join("original")).ok()?;
            let mut changed = false;
            let mut allowed = false;
            let mut hook_exit = None;
            let git_exit = if let Some(repo) =
                snapshot(request, Instant::now() + self.request_timeout, Some(copy))
                && remote.tip.head == intent.expected
                && valid()
            {
                publish(&runtime, copy, &repo, &remote, request, |stdin| {
                    hook_exit = run_hook(&runtime, copy, &repo, stdin);
                    if hook_exit == Some(0) {
                        changed =
                            prepare().is_none() || !remote.unchanged() || read()?.tip != remote.tip;
                        allowed = !changed && valid();
                    }
                    Some(allowed)
                })
            } else {
                changed = true;
                None
            };
            // The initial tip is only a precondition. Even a stopped preflight
            // must observe its own final tip before completing the receipt.
            let remote = read().map(|r| r.tip);
            let result = match (&remote, git_exit, hook_exit) {
                (Some(_), None, None) if changed => PushResult::Changed,
                (Some(tip), Some(0), Some(0))
                    if allowed
                        && copy.join("gate/verified").is_file()
                        && tip.head.as_ref() == Some(&intent.version.head) =>
                {
                    PushResult::Pushed
                }
                (Some(_), Some(1..=125), Some(1..=125)) => PushResult::Rejected,
                (Some(_), Some(1..=125), Some(0)) if changed => PushResult::Changed,
                _ => PushResult::Unknown,
            };
            Some(PushReport {
                started_ms,
                ended_ms: now(),
                result,
                git_exit,
                hook_exit,
                remote,
            })
        });
        reply
    }
}

fn snapshot(
    request: &PushRequest,
    deadline: Instant,
    copy: Option<&Path>,
) -> Option<ValidatedGitRepo> {
    let p = &request.probe.permit;
    let intent = &request.intent;
    let WorktreeState::Clean((version, repo)) = binding::inspect_snapshot(
        p,
        deadline,
        &AtomicBool::new(false),
        copy.map(|c| c.join("work")).as_deref(),
    )?
    else {
        return None;
    };
    let reference = format!("refs/heads/{}", p.branch);
    if version != intent.version
        || commit::git(&repo, &["rev-list", "--parents", "-1", "HEAD"], deadline)?.trim_end()
            != format!("{} {}", version.head, intent.base)
        || fs::read_to_string(repo.shadow.path.join(reference))
            .ok()?
            .trim_end()
            != version.head
        || commit::git(
            &repo,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/replace",
                "refs/remotes",
            ],
            deadline,
        )?
        .lines()
        .any(|r| {
            r.starts_with("refs/replace/")
                || r.strip_prefix("refs/remotes/")
                    .and_then(|s| s.split_once('/'))
                    .is_some_and(|(_, branch)| branch == p.branch)
        })
    {
        return None;
    }
    let invalid = GitOpError::InvalidGitMetadata;
    let (hooks, _) = openat_dir_same_dev(
        repo.commondir_fd.as_fd(),
        c"hooks",
        repo.commondir_dev,
        invalid,
    )
    .ok()?;
    let (_, bytes, meta) = openat_reg_read_bounded_keep_fd(
        hooks.as_fd(),
        c"pre-push",
        repo.commondir_dev,
        65536,
        invalid,
        invalid,
    )
    .ok()?;
    if meta.st_mode & 0o100 == 0 || sha256_hex(&bytes) != intent.permit.pre_push {
        return None;
    }
    if let Some(copy) = copy {
        executable(&copy.join("original/pre-push"), &bytes)?;
    }
    Some(repo)
}

// The only eligible destination is a private SHA-1, files-backend bare
// substitute created with an empty template. Never mount its config or hooks.
struct Remote {
    root: PinnedAllowedRoot,
    heads: PinnedAllowedRoot,
    objects: PinnedAllowedRoot,
    tip: PushRemote,
}

const BARE: &str = "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = true\n";
const HEAD: &str = "ref: refs/heads/main\n";

fn entries(dir: &PinnedAllowedRoot, allowed: &[&str]) -> Option<bool> {
    let mut found = false;
    for entry in fs::read_dir(format!("/proc/self/fd/{}", dir.fd().as_raw_fd())).ok()? {
        found = true;
        let name = entry.ok()?.file_name();
        if !allowed.contains(&name.to_str()?) {
            return None;
        }
    }
    Some(found)
}

impl Remote {
    fn open(state: &Path, p: &WorktreePermit, permit: &PushPermit) -> Option<Self> {
        let path = state.join("push.git");
        let root = PinnedAllowedRoot::open(&path).ok()?;
        let st = fstat_fd(root.fd()).ok()?;
        if (st.st_dev, st.st_ino) != permit.remote
            || st.st_uid != p.uid
            || st.st_mode & 0o077 != 0
            || p.directories.contains(&permit.remote)
        {
            return None;
        }
        let file = |dir: &PinnedAllowedRoot, name: &CStr| {
            let invalid = GitOpError::InvalidGitMetadata;
            let (_, bytes, _) =
                openat_reg_read_bounded_keep_fd(dir.fd(), name, root.dev(), 256, invalid, invalid)
                    .ok()?;
            String::from_utf8(bytes).ok()
        };
        entries(&root, &["HEAD", "config", "objects", "refs"])?;
        if file(&root, c"HEAD")? != HEAD || file(&root, c"config")? != BARE {
            return None;
        }
        let pin = |name: &str| {
            PinnedAllowedRoot::open(&path.join(name))
                .ok()
                .filter(|d| d.dev() == root.dev())
        };
        let objects = pin("objects")?;
        entries(&pin("objects/info")?, &[])?;
        entries(&pin("refs")?, &["heads", "tags"])?;
        entries(&pin("refs/tags")?, &[])?;
        let heads = pin("refs/heads")?;
        let (kind, name) = p.branch.split_once('/')?;
        let head = if entries(&heads, &[kind])? {
            let dir = pin(&format!("refs/heads/{kind}"))?;
            if entries(&dir, &[name])? {
                let value = file(&dir, &CString::new(name).ok()?)?;
                Some(value.strip_suffix('\n')?.to_owned())
            } else {
                None
            }
        } else {
            None
        };
        let tip = PushRemote { head };
        let remote = Self {
            root,
            heads,
            objects,
            tip,
        };
        (remote.tip.valid() && remote.unchanged()).then_some(remote)
    }

    fn unchanged(&self) -> bool {
        [&self.root, &self.heads, &self.objects]
            .iter()
            .all(|d| d.verify_unchanged().is_ok())
    }
}

fn executable(path: &Path, bytes: &[u8]) -> Option<()> {
    fs::write(path, bytes).ok()?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o500)).ok()
}

// This bridge runs as the pre-push hook of the actual Git process. The
// publisher cannot receive a grant from the candidate's mount namespace.
const BRIDGE: &str = r#"#!/bin/sh
set -eu
test "$#" = 2 && test "$1" = /remote && test "$2" = /remote || exit 1
cat > /gate/input
: > /gate/ready
while ! test -f /gate/allow; do
    test ! -f /gate/stop || exit 1
    sleep 0.05
done
"#;

// Even if Git does not invoke the bridge, the receiving end rejects the
// update. Git's own reference transaction enforces the old value at write.
const RECEIVE: &str = r#"#!/bin/sh
set -eu
test -f /gate/allow
IFS= read -r line
test "$line" = "$UPDATE"
if read -r extra; then exit 1; fi
: > /gate/accepted
"#;

// Git does not propagate post-receive failures to the pusher. Require
// positive evidence from this transaction as well as Git's own exit code.
const VERIFY: &str = r#"#!/bin/sh
set -eu
test -f /gate/accepted
read -r old head ref
test "$old $head $ref" = "$UPDATE"
test "$(git rev-parse --verify "$ref")" = "$head"
test "$(git rev-list --parents -1 "$head")" = "$head $BASE"
test "$(git rev-parse --verify "$head^{tree}")" = "$TREE"
: > /gate/verified
"#;

fn base(
    runtime: &PinnedAllowedRoot,
    work: &Path,
    meta: &Path,
    hooks: &Path,
    observer: i32,
) -> Option<Command> {
    runtime.verify_unchanged().ok()?;
    let mut cmd = sandbox_base(runtime.canonical_path(), work, observer);
    cmd.arg("--ro-bind")
        .arg(meta)
        .arg("/meta")
        .arg("--ro-bind")
        .arg(hooks)
        .arg("/hooks")
        .args([
            "--setenv",
            "GIT_CONFIG_NOSYSTEM",
            "1",
            "--setenv",
            "GIT_CONFIG_GLOBAL",
            "/dev/null",
            "--setenv",
            "GIT_ALLOW_PROTOCOL",
            "file",
            "--setenv",
            "GIT_NO_REPLACE_OBJECTS",
            "1",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Some(cmd)
}

fn run_hook(
    runtime: &PinnedAllowedRoot,
    copy: &Path,
    repo: &ValidatedGitRepo,
    input: &[u8],
) -> Option<i32> {
    let (events, observer) = std::io::pipe().ok()?;
    let mut cmd = base(
        runtime,
        &copy.join("work"),
        &repo.shadow.path,
        &copy.join("original"),
        observer.as_raw_fd(),
    )?;
    let (stdin, mut writer) = pipe().ok()?;
    writer.write_all(input).ok()?;
    drop(writer);
    let mut child = cmd
        .stdin(stdin)
        .args([
            "--setenv",
            "GIT_DIR",
            "/meta",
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
            "--",
            "/hooks/pre-push",
            "/remote",
            "/remote",
        ])
        .spawn()
        .ok()?;
    drop(observer);
    let status = child.wait().ok()?;
    inner_code(events).filter(|code| status.code() == Some(*code))
}

fn publish(
    runtime: &PinnedAllowedRoot,
    copy: &Path,
    repo: &ValidatedGitRepo,
    remote: &Remote,
    request: &PushRequest,
    hook: impl FnOnce(&[u8]) -> Option<bool>,
) -> Option<i32> {
    let gate = copy.join("gate");
    let hooks = copy.join("hooks");
    let work = copy.join("empty");
    let bare = copy.join("bare");
    for path in [
        &gate,
        &hooks,
        &work,
        &bare.join("objects"),
        &bare.join("refs/heads"),
    ] {
        fs::create_dir_all(path).ok()?;
    }
    fs::write(bare.join("config"), BARE).ok()?;
    fs::write(bare.join("HEAD"), HEAD).ok()?;
    executable(&hooks.join("pre-push"), BRIDGE.as_bytes())?;
    executable(&hooks.join("pre-receive"), RECEIVE.as_bytes())?;
    executable(&hooks.join("post-receive"), VERIFY.as_bytes())?;
    let reference = format!("refs/heads/{}", request.probe.permit.branch);
    let head = &request.intent.version.head;
    let expected = request.intent.expected.as_deref().unwrap_or("");
    let old = if expected.is_empty() {
        "0000000000000000000000000000000000000000"
    } else {
        expected
    };
    let input = format!("{reference} {head} {reference} {old}\n");
    let (events, observer) = std::io::pipe().ok()?;
    let mut cmd = base(
        runtime,
        &work,
        &repo.shadow.path,
        &hooks,
        observer.as_raw_fd(),
    )?;
    cmd.arg("--bind")
        .arg(&gate)
        .arg("/gate")
        .arg("--ro-bind")
        .arg(&bare)
        .arg("/remote");
    let mounts = [
        (remote.heads.fd().as_raw_fd(), "/remote/refs/heads"),
        (remote.objects.fd().as_raw_fd(), "/remote/objects"),
    ];
    for (fd, path) in mounts {
        cmd.arg("--bind-fd").arg(fd.to_string()).arg(path);
    }
    // SAFETY: sandbox_base closes every extra FD. Only pinned directories
    // are passed to the trusted publisher's bind-fd setup, never to run_hook.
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
    if !remote.unchanged() {
        return None;
    }
    let mut child = cmd
        .args([
            "--setenv",
            "UPDATE",
            &format!("{old} {head} {reference}"),
            "--setenv",
            "TREE",
            &request.intent.version.tree,
            "--setenv",
            "BASE",
            &request.intent.base,
            "--",
            "/usr/bin/git",
            "--git-dir=/meta",
            "--work-tree=/work",
            "-c",
            "core.hooksPath=/hooks",
            "push",
            "--no-recurse-submodules",
            "--receive-pack=git -c core.hooksPath=/hooks -c receive.autogc=false receive-pack",
            &format!("--force-with-lease={reference}:{expected}"),
            "/remote",
            &format!("{reference}:{reference}"),
        ])
        .spawn()
        .ok()?;
    drop(observer);
    let deadline = Instant::now() + Duration::from_secs(15);
    while child.try_wait().ok()?.is_none() {
        if gate.join("ready").is_file() || Instant::now() >= deadline {
            let approved = gate.join("ready").is_file()
                && fs::read(gate.join("input"))
                    .ok()
                    .filter(|bytes| *bytes == input.as_bytes())
                    .and_then(|bytes| hook(&bytes))
                    == Some(true);
            if fs::write(gate.join(if approved { "allow" } else { "stop" }), []).is_err() {
                child.kill().ok()?;
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = child.wait().ok()?;
    inner_code(events).filter(|code| status.code() == Some(*code))
}
