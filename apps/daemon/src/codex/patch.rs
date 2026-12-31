//! Dedicated offline Codex turn. Only the original file-change item can supply
//! a diff. The subsequent approval request contains no file data.
use crate::{
    checks::now,
    git::{GitService, PatchWorkspace},
};
use clowder_protocol::{
    DevelopmentProbe, FilePatch, InteractionDecision, PatchProgress, PatchReceipt, PatchRequest,
    StrictValue, WorktreeVersion,
};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::Write,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::{DirBuilderExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdout, Command},
    sync::watch,
};

use serde_json::{Value, json};
use std::collections::HashSet;

mod delivery;
pub use delivery::deliver;

struct Turn {
    thread: String,
    turn: String,
    seen: HashSet<String>,
    item: Option<String>,
}

struct Change {
    path: String,
    diff: String,
}

impl Turn {
    fn new(thread: String, turn: String) -> Self {
        Self {
            thread,
            turn,
            seen: HashSet::new(),
            item: None,
        }
    }
    fn matches(&self, data: &Value) -> bool {
        data["threadId"] == self.thread && data["turnId"] == self.turn
    }
    fn started(&mut self, data: &Value, files: &[String]) -> Option<Change> {
        let item = &data["item"];
        let id = item["id"].as_str()?;
        let [edit] = item["changes"].as_array()?.as_slice() else {
            return None;
        };
        let path = edit["path"].as_str()?.strip_prefix("/repo/")?;
        let diff = edit["diff"].as_str()?;
        if !self.matches(data)
            || self.item.is_some()
            || item["type"] != "fileChange"
            || id.is_empty()
            || self.seen.len() >= 16
            || !self.seen.insert(id.into())
            || !files.iter().any(|file| file == path)
            || edit["kind"] != json!({"type":"update","move_path":null})
            || diff.is_empty()
            || diff.len() > clowder_protocol::MAX_PATCH_DIFF_BYTES
            || !diff.ends_with('\n')
            || diff.chars().any(|c| {
                c.is_control() && !matches!(c, '\n' | '\t')
                    || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
            })
        {
            return None;
        }
        self.item = Some(id.into());
        Some(Change {
            path: path.into(),
            diff: diff.into(),
        })
    }
    fn approval(&mut self, data: &Value) -> Option<String> {
        if !self.matches(data)
            || !data["grantRoot"].is_null()
            || self.item.as_deref() != Some(data["itemId"].as_str()?)
        {
            return None;
        }
        self.item.take()
    }
}

// No fuzzy matching or patch subprocess. Verify hunk locations, counts and
// every removed/context line against the actual bytes, then compare the result
// with Codex's complete output before publishing it.
impl Change {
    fn after(&self, before: &str) -> Option<String> {
        let mut src = before.split_inclusive('\n').peekable();
        let mut result = String::new();
        let mut old = 0;
        let mut new = 0;
        let mut lines = self.diff.split_inclusive('\n').peekable();
        while let Some(header) = lines.next() {
            let (a, b) = header
                .strip_prefix("@@ -")?
                .strip_suffix(" @@\n")?
                .split_once(" +")?;
            let (start, count) = range(a)?;
            let (to, added) = range(b)?;
            if start < old || count == 0 && added == 0 {
                return None;
            }
            while old < start {
                result.push_str(src.next()?);
                old += 1;
                new += 1;
            }
            if to != new {
                return None;
            }
            while lines.peek().is_some_and(|s| !s.starts_with("@@ ")) {
                let line = lines.next()?;
                let content = line.get(1..)?;
                match line.as_bytes()[0] {
                    b'-' | b' ' | b'+' => (),
                    _ => return None,
                }
                if !line.starts_with('+') {
                    if src.next()? != content {
                        return None;
                    }
                    old += 1;
                }
                if !line.starts_with('-') {
                    result.push_str(content);
                    new += 1;
                }
            }
            if old != start.checked_add(count)? || new != to.checked_add(added)? {
                return None;
            }
        }
        result.extend(src);
        (result != before && result.len() <= 65536).then_some(result)
    }
}

fn range(value: &str) -> Option<(usize, usize)> {
    let (first, count) = value.split_once(',').unwrap_or((value, "1"));
    let count = count.parse::<usize>().ok()?;
    let first = first.parse::<usize>().ok()?;
    Some((first.checked_sub(usize::from(count != 0))?, count))
}

struct Pending {
    native: Value,
    request: Value,
    fd: OwnedFd,
    before: String,
    after: String,
    patch: FilePatch,
}

struct CopyDir(PathBuf);
impl Drop for CopyDir {
    fn drop(&mut self) {
        if fs::remove_dir_all(&self.0).is_err() {
            eprintln!("无法清理本次开发副本。");
        }
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub struct Session {
    original: PatchRequest,
    workspace: PatchWorkspace,
    io: Protocol,
    turn: Turn,
    copy: CopyDir,
    next: u64,
    pending: Option<Pending>,
    test_exit: Option<i32>,
}

struct Protocol {
    child: Child,
    stdout: BufReader<ChildStdout>,
}

impl Protocol {
    async fn send(&mut self, mut msg: Value) -> Option<()> {
        msg["jsonrpc"] = json!("2.0");
        let mut body = serde_json::to_vec(&msg).ok()?;
        body.push(b'\n');
        self.child.stdin.as_mut()?.write_all(&body).await.ok()
    }

    async fn read(&mut self) -> Option<Value> {
        let mut buf = Vec::new();
        (&mut self.stdout)
            .take(256 * 1024)
            .read_until(b'\n', &mut buf)
            .await
            .ok()?;
        if !buf.ends_with(b"\n") {
            return None;
        }
        Some(
            serde_json::from_slice::<StrictValue>(&buf)
                .ok()?
                .into_inner(),
        )
    }

    async fn call(&mut self, id: u32, method: &str, params: Value) -> Option<Value> {
        self.send(json!({"id":id,"method":method,"params":params}))
            .await?;
        loop {
            let frame = self.read().await?;
            if !frame["id"].is_null() {
                return (frame["id"] == id && frame.get("method").is_none())
                    .then(|| frame["result"].clone());
            }
        }
    }

    async fn connect(
        binary: &File,
        copy: &Path,
        port: u16,
        files: &[String],
        rollout: Option<&delivery::Rollout>,
    ) -> Option<Self> {
        // The trial host must have no network interface other than loopback.
        // Only its local offline provider is used. Codex's own read-only
        // sandbox provides a further boundary for ordinary shell commands.
        for entry in fs::read_dir("/sys/class/net").ok()? {
            if entry.ok()?.file_name() != "lo" {
                return None;
            }
        }
        let mut cmd = Command::new("/usr/bin/bwrap");
        let fd = binary.as_raw_fd();
        cmd.env_clear()
            .current_dir("/")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .args([
                "--unshare-all",
                "--share-net",
                "--new-session",
                "--die-with-parent",
                "--clearenv",
                "--ro-bind",
                "/usr",
                "/usr",
                "--ro-bind",
                "/lib",
                "/lib",
                "--ro-bind",
                "/lib64",
                "/lib64",
                "--ro-bind",
                "/bin",
                "/bin",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--tmpfs",
                "/tmp",
                "--dir",
                "/tmp/codex",
                "--setenv",
                "HOME",
                "/tmp",
                "--setenv",
                "CODEX_HOME",
                "/tmp/codex",
                "--setenv",
                "SHELL",
                "/bin/bash",
                "--setenv",
                "PATH",
                "/tool:/usr/bin:/bin",
                "--setenv",
                "LANG",
                "C.UTF-8",
                "--ro-bind-fd",
                &fd.to_string(),
                "/tool/codex",
                "--ro-bind",
            ])
            .arg(copy)
            .arg("/repo");
        for file in files {
            cmd.arg("--bind")
                .arg(copy.join(file))
                .arg(format!("/repo/{file}"));
        }
        let history = rollout.map(|r| r.file.as_raw_fd());
        if let Some(r) = rollout {
            cmd.arg(if r.writable { "--bind-fd" } else { "--file" })
                .arg(r.file.as_raw_fd().to_string())
                .arg(&r.path);
        }
        let provider = format!(
            r#"model_providers.offline={{name="offline",base_url="http://127.0.0.1:{port}/v1",wire_api="responses",request_max_retries=0,stream_max_retries=0}}"#
        );
        cmd.args([
            "--chdir",
            "/repo",
            "--",
            "/tool/codex",
            "app-server",
            "--listen",
            "stdio://",
            "-c",
            r#"model_provider="offline""#,
            "-c",
            &provider,
        ]);
        // SAFETY: async-signal-safe only. bwrap consumes the pinned executable
        // descriptor before starting the tool, all other descriptors stay closed.
        unsafe {
            cmd.pre_exec(move || {
                if libc::syscall(
                    libc::SYS_close_range,
                    3u32,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) != 0
                    || libc::fcntl(fd, libc::F_SETFD, 0) != 0
                    || history.is_some_and(|fd| libc::fcntl(fd, libc::F_SETFD, 0) != 0)
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().ok()?;
        let stdout = BufReader::new(child.stdout.take()?);
        let mut io = Self { child, stdout };
        io.call(
            1,
            "initialize",
            json!({"clientInfo":{"name":"clowder","version":"1"}}),
        )
        .await?;
        io.send(json!({"method":"initialized","params":{}})).await?;
        Some(io)
    }

    async fn launch(
        binary: &File,
        copy: &Path,
        port: u16,
        files: &[String],
    ) -> Option<(Self, String)> {
        let mut io = Self::connect(binary, copy, port, files, None).await?;
        let info = io.call(2, "thread/start", json!({
            "cwd": "/repo", "model": "gpt-5.4", "sandbox": "read-only", "approvalPolicy": "on-request"
        })).await?;
        if info["modelProvider"] != "offline"
            || info["sandbox"]["type"] != "readOnly"
            || info["approvalPolicy"] != "on-request"
            || info["cwd"] != "/repo"
        {
            return None;
        }
        let thread = info["thread"]["id"].as_str()?.to_owned();
        if thread.is_empty()
            || (files.is_empty()
                && (info["thread"]["turns"] != json!([]) || info["model"] != "gpt-5.4"))
        {
            return None;
        }
        Some((io, thread))
    }

    async fn start(&mut self, thread: String, prompt: &str) -> Option<Turn> {
        let info = self
            .call(
                3,
                "turn/start",
                json!({
                    "threadId": thread, "model": "gpt-5.4", "input": [{"type":"text","text":prompt}]
                }),
            )
            .await?;
        let turn = info["turn"]["id"].as_str()?.to_owned();
        if thread.is_empty() || turn.is_empty() {
            return None;
        }
        Some(Turn::new(thread, turn))
    }
}

impl Session {
    pub fn inspect(&self, probe: &DevelopmentProbe) -> Option<WorktreeVersion> {
        let target = &self.original.target;
        if target.probe.permit != probe.probe.permit
            || target.probe.generation != probe.probe.generation
            || target.scope != probe.scope
            || target.authority != probe.authority
        {
            return None;
        }
        self.workspace.verify()?;
        Some(self.original.base.clone())
    }

    pub async fn open(
        git: &GitService,
        request: &PatchRequest,
        binary: &File,
        root: &Path,
        port: u16,
    ) -> Option<Self> {
        if request.revision != 2
            || request.answer.is_some()
            || !request.base.valid()
            || !request.target.scope.valid()
        {
            return None;
        }
        let path = root.join("copy");
        fs::DirBuilder::new().mode(0o700).create(&path).ok()?;
        let copy = CopyDir(path);
        let workspace = git.patch_workspace(&request.target, &request.base, &copy.0)?;
        let prompt = format!(
            "Review the synthetic project. Propose one file update per patch for {}. Run python3 -B test.py if available.",
            request.target.scope.files.join(", ")
        );
        let (mut io, thread) =
            Protocol::launch(binary, &copy.0, port, &request.target.scope.files).await?;
        let turn = io.start(thread, &prompt).await?;
        Some(Self {
            original: request.clone(),
            workspace,
            io,
            turn,
            copy,
            next: 2,
            pending: None,
            test_exit: None,
        })
    }

    fn check_copy(&self, path: &str, expected: &str) -> Option<()> {
        let path = self.copy.0.join(path);
        let meta = path.symlink_metadata().ok()?;
        (meta.is_file()
            && meta.len() == expected.len() as u64
            && fs::read(path).ok()? == expected.as_bytes())
        .then_some(())
    }

    pub async fn advance(
        &mut self,
        request: &PatchRequest,
        root: &Path,
        cancel: &watch::Receiver<bool>,
    ) -> Option<PatchProgress> {
        let live = || !*cancel.borrow() && cancel.has_changed().is_ok();
        let mut expected = self.original.clone();
        expected.revision = self.next;
        expected
            .target
            .probe
            .request_id
            .clone_from(&request.target.probe.request_id);
        expected.answer.clone_from(&request.answer);
        if !live() || &expected != request || self.pending.is_some() != request.answer.is_some() {
            return None;
        }
        self.next += 2;
        self.workspace.verify()?;
        let mut receipt = None;
        if let Some(answer) = &request.answer {
            let pending = self.pending.take()?;
            let patch = &pending.patch;
            if patch != &answer.patch {
                return None;
            }
            let (decision, status, result) = match answer.decision {
                InteractionDecision::Once => ("accept", "completed", &pending.after),
                InteractionDecision::Reject => ("decline", "declined", &pending.before),
                _ => return None,
            };
            let started = now();
            self.workspace
                .checked_source(&patch.path, &pending.fd, &pending.before)?;
            self.check_copy(&patch.path, &pending.before)?;
            let mut record = File::options()
                .create_new(true)
                .mode(0o600)
                .write(true)
                .open(root.join(&patch.item))
                .ok()?;
            writeln!(
                record,
                "{} {} {} {}",
                request.revision,
                started,
                decision,
                digest(&serde_json::to_vec(request).ok()?)
            )
            .ok()?;
            record.sync_all().ok()?;
            File::open(root).ok()?.sync_all().ok()?;
            if !live() {
                return None;
            }
            self.io
                .send(json!({"id":pending.request,"result":{"decision":decision}}))
                .await?;
            let native_status = loop {
                let frame = self.io.read().await?;
                if !frame["id"].is_null()
                    || matches!(
                        frame["method"].as_str(),
                        Some("error" | "turn/completed" | "item/started")
                    )
                {
                    return None;
                }
                if frame["method"] == "item/completed" {
                    let data = &frame["params"];
                    let item = &data["item"];
                    if !self.turn.matches(data)
                        || item["type"] != "fileChange"
                        || item["id"] != pending.native["id"]
                        || item["changes"] != pending.native["changes"]
                        || item["status"] != status
                    {
                        return None;
                    }
                    break item["status"].as_str()?.to_owned();
                }
            };
            self.check_copy(&patch.path, result)?;
            let actual = if answer.decision == InteractionDecision::Once {
                self.test_exit = None;
                self.workspace
                    .install(&patch.path, &pending.fd, &pending.before, result, &live)?
            } else {
                self.workspace.verify()?;
                self.workspace
                    .checked_source(&patch.path, &pending.fd, result)?
            };
            if &actual != result {
                return None;
            }
            let readback = digest(actual.as_bytes());
            let ended = now();
            writeln!(record, "{} {} {}", status, ended, readback).ok()?;
            record.sync_all().ok()?;
            receipt = Some(PatchReceipt {
                answer: answer.clone(),
                native_status,
                started,
                ended,
                readback,
            });
        }
        let mut proposed = None;
        loop {
            let frame = self.io.read().await?;
            let data = &frame["params"];
            let item = &data["item"];
            if !frame["id"].is_null() {
                if frame["method"] != "item/fileChange/requestApproval" {
                    return None;
                }
                self.turn.approval(data)?;
                let (native, change): (Value, Change) = proposed.take()?;
                self.workspace.verify()?;
                let (fd, before) = self.workspace.source(&change.path)?;
                self.check_copy(&change.path, &before)?;
                let after = change.after(&before)?;
                let patch = FilePatch {
                    item: digest(
                        &serde_json::to_vec(&(request.revision, &native, &frame["id"])).ok()?,
                    )[..32]
                        .into(),
                    path: change.path,
                    diff: change.diff,
                    before: digest(before.as_bytes()),
                    after: digest(after.as_bytes()),
                };
                self.pending = Some(Pending {
                    native,
                    request: frame["id"].clone(),
                    fd,
                    before,
                    after,
                    patch: patch.clone(),
                });
                return Some(PatchProgress {
                    pending: Some(patch),
                    receipt,
                    test_exit: self.test_exit,
                });
            }
            match frame["method"].as_str()? {
                "item/started" if item["type"] == "fileChange" => {
                    proposed = Some((
                        item.clone(),
                        self.turn.started(data, &self.original.target.scope.files)?,
                    ));
                }
                "item/completed"
                    if item["type"] == "commandExecution"
                        && self.turn.matches(data)
                        && matches!(
                            item["command"].as_str(),
                            Some(
                                "/bin/bash -lc 'python3 -B test.py'"
                                    | "/usr/bin/bash -lc 'python3 -B test.py'"
                            )
                        )
                        && item["cwd"] == "/repo" =>
                {
                    self.test_exit = item["exitCode"].as_i64().and_then(|v| v.try_into().ok());
                }
                "item/completed" if item["type"] == "fileChange" => return None,
                "error" => return None,
                "turn/completed" => {
                    if proposed.is_some()
                        || data["threadId"] != self.turn.thread
                        || data["turn"]["id"] != self.turn.turn
                        || data["turn"]["status"] != "completed"
                    {
                        return None;
                    }
                    self.workspace.verify()?;
                    return Some(PatchProgress {
                        pending: None,
                        receipt,
                        test_exit: self.test_exit,
                    });
                }
                _ => {}
            }
        }
    }
}

// This path only opens the sealed turn journal. It must never launch Codex.
pub fn review_end(
    git: &GitService,
    local: &clowder_protocol::WorktreePermit,
    request: &clowder_protocol::ReviewRequest,
    generation: Option<u64>,
    current: u64,
    state: &Path,
    cached: Option<clowder_protocol::ReviewResult>,
) -> Option<clowder_protocol::ReviewResult> {
    use std::io::Read;
    git.review_identity(local, request, generation, current)?;
    let job = request.job.as_ref()?;
    if !job.valid_for(&request.probe) {
        return None;
    }
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(state.join(format!("review-{}", job.submit.child_request_id)))
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut record = String::new();
    file.take(513).read_to_string(&mut record).ok()?;
    if !review_ended(&record, &job.submit.delegation_id, &job.fingerprint()?) {
        return None;
    }
    use clowder_protocol::ReviewResult;
    let Some(result) = cached else {
        return Some(ReviewResult::Ended);
    };
    let expected = review_digest(&result)?;
    record
        .lines()
        .nth(1)?
        .starts_with(&format!("{expected} "))
        .then_some(result)
}

fn review_digest(result: &clowder_protocol::ReviewResult) -> Option<String> {
    use clowder_protocol::ReviewResult;
    Some(match result {
        ReviewResult::Completed(answer) => digest(answer.as_bytes()),
        ReviewResult::Interrupted => digest(b"clowder:review:interrupted"),
        _ => return None,
    })
}

fn review_ended(record: &str, id: &str, fingerprint: &str) -> bool {
    if record.len() > 512 || !record.ends_with('\n') {
        return false;
    }
    let Some((start, end)) = record[..record.len() - 1].split_once('\n') else {
        return false;
    };
    let Some(started) = start.strip_prefix(&format!("{id} {fingerprint} ")) else {
        return false;
    };
    let Some((hash, ended)) = end.split_once(' ') else {
        return false;
    };
    hash.len() == 64
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
        && matches!((started.parse::<u64>(),ended.parse::<u64>()), (Ok(a),Ok(b)) if a>0 && b>=a)
}

// A separate process, private HOME and new native thread even for the probe.
// No write overlays and no approval handler are installed for a review.
pub async fn review(
    git: &GitService,
    local: &clowder_protocol::WorktreePermit,
    request: &clowder_protocol::ReviewRequest,
    generation: Option<u64>,
    binary: &File,
    state: &Path,
    port: u16,
) -> Option<clowder_protocol::ReviewResult> {
    use clowder_protocol::ReviewResult;
    if !clowder_protocol::is_valid_chat_request_id(&request.request_id)
        || request
            .job
            .as_ref()
            .is_some_and(|job| !job.valid_for(&request.probe))
    {
        return None;
    }
    let path = state.join(format!("copy-{}", request.request_id));
    fs::DirBuilder::new().mode(0o700).create(&path).ok()?;
    let copy = CopyDir(path);
    git.review_snapshot(local, request, generation, &copy.0)?;
    let (mut io, thread) = Protocol::launch(binary, &copy.0, port, &[]).await?;
    let Some(job) = &request.job else {
        return Some(ReviewResult::ReadOnly);
    };
    let mut record = File::options()
        .create_new(true)
        .mode(0o600)
        .write(true)
        .open(state.join(format!("review-{}", job.submit.child_request_id)))
        .ok()?;
    writeln!(
        record,
        "{} {} {}",
        job.submit.delegation_id,
        job.fingerprint()?,
        now()
    )
    .ok()?;
    record.sync_all().ok()?;
    File::open(state).ok()?.sync_all().ok()?;
    let turn = io.start(thread, &job.prompt).await?;
    let mut answer = None;
    loop {
        let frame = io.read().await?;
        let data = &frame["params"];
        if !frame["id"].is_null() {
            return None;
        }
        match frame["method"].as_str()? {
            "error" => return None,
            "item/started" | "item/completed" if data["item"]["type"] == "fileChange" => {
                return None;
            }
            "item/completed" if data["item"]["type"] == "agentMessage" => {
                let text = data["item"]["text"].as_str()?;
                if !turn.matches(data)
                    || text.trim().is_empty()
                    || text.len() > clowder_protocol::MAX_DELEGATION_RESULT_SUMMARY_BYTES
                {
                    return None;
                }
                answer = Some(text.to_owned());
            }
            "turn/completed" => {
                if data["threadId"] != turn.thread || data["turn"]["id"] != turn.turn {
                    return None;
                }
                let result = match data["turn"]["status"].as_str()? {
                    "completed" => ReviewResult::Completed(answer?),
                    "interrupted" => ReviewResult::Interrupted,
                    _ => return None,
                };
                writeln!(record, "{} {}", review_digest(&result)?, now()).ok()?;
                record.sync_all().ok()?;
                return Some(result);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn only_an_exact_complete_review_journal_proves_the_turn_ended() {
        let start = format!("delegate {} 12\n", digest(b"prompt"));
        let full = format!("{start}{} 13\n", digest(b"answer"));
        let ended = |s: &str| review_ended(s, "delegate", &digest(b"prompt"));
        assert!(ended(&full));
        assert!(!ended(&start));
        assert!(!ended(full.trim_end()));
        assert!(!ended(&format!("{start}bad 13\n")));
        assert!(!ended(&format!("{start}{} 11\n", digest(b"answer"))));
        assert!(!review_ended(&full, "another", &digest(b"prompt")));
        assert!(!review_ended(&full, "delegate", &digest(b"another")));
    }

    #[test]
    fn approval_requires_the_original_file_change_in_this_turn() {
        let change = json!({"threadId":"t","turnId":"u","item":{"id":"a","type":"fileChange","changes":[
           {"path":"/repo/src/demo.py","kind":{"type":"update","move_path":null},"diff":"@@ -1 +1 @@\n-old\n+new\n"}
        ]}});
        let approval = json!({"threadId":"t","turnId":"u","itemId":"a"});
        let files = vec!["src/demo.py".to_owned()];
        let mut turn = Turn::new("t".into(), "u".into());
        assert!(turn.approval(&approval).is_none());
        let proposed = turn.started(&change, &files).unwrap();
        assert_eq!(proposed.path, "src/demo.py");
        assert_eq!(proposed.after("old\n").unwrap(), "new\n");
        assert!(proposed.after("moved\n").is_none());
        for field in ["threadId", "turnId", "itemId", "grantRoot"] {
            let mut wrong = approval.clone();
            wrong[field] = json!("other");
            assert!(turn.approval(&wrong).is_none());
        }
        assert!(turn.approval(&approval).is_some());
        assert!(turn.approval(&approval).is_none());
        for path in [
            "/repo/src/other.py",
            "/repo/src/../src/demo.py",
            "/repo2/src/demo.py",
        ] {
            let mut other = change.clone();
            other["item"]["changes"][0]["path"] = json!(path);
            let mut turn = Turn::new("t".into(), "u".into());
            assert!(turn.started(&other, &files).is_none());
        }
    }
}
