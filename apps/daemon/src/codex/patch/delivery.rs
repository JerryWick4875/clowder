//! A private, dedicated rollout is the only state shared with offline Codex.
//! Never mount the host's CODEX_HOME or let the tool select a different thread.
use super::*;
use clowder_protocol::{DeliveryAction, DeliveryRequest, ReviewDelivery, WorktreePermit};
use std::os::unix::fs::{FileExt, MetadataExt};

pub(super) struct Rollout {
    pub file: File,
    pub path: String,
    pub writable: bool,
}

impl Rollout {
    // The pinned prefix must establish a completed turn before any append.
    // Codex itself must also resume this ID and return its prior user input.
    fn completed_origin(history: &[u8], thread: &str) -> bool {
        let Some(prefix) = history.strip_suffix(b"\n") else {
            return false;
        };
        let decode = |line: &[u8]| {
            serde_json::from_slice::<StrictValue>(line)
                .ok()
                .map(StrictValue::into_inner)
        };
        let mut entries = prefix.split(|&c| c == b'\n');
        let (Some(initial), Some(end)) = (
            entries.next().and_then(decode),
            entries.next_back().and_then(decode),
        ) else {
            return false;
        };
        initial["type"] == "session_meta"
            && initial["payload"]["id"] == thread
            && initial["payload"]["cwd"] == "/repo"
            && initial["payload"]["model_provider"] == "offline"
            && end["type"] == "event_msg"
            && end["payload"]["type"] == "task_complete"
    }

    fn open(state: &Path, thread: &str, request: &DeliveryRequest) -> Option<Self> {
        let dir = state.join("implementation");
        let uid = request.probe.permit.uid;
        let metadata = dir.symlink_metadata().ok()?;
        if !metadata.is_dir()
            || metadata.uid() != uid
            || metadata.mode() & 0o077 != 0
            || thread.len() != 36
            || !thread.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        {
            return None;
        }
        let mut entries = dir.read_dir().ok()?;
        let entry = entries.next()?.ok()?;
        let name = entry.file_name();
        let name = name.to_str()?;
        let time = name
            .strip_prefix("rollout-")?
            .strip_suffix(&format!("-{thread}.jsonl"))?;
        if entries.next().is_some()
            || time.len() != 19
            || !time
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'T' | b'-'))
        {
            return None;
        }
        let path = format!(
            "/tmp/codex/sessions/{}/{}/{}/{name}",
            &time[..4],
            &time[5..7],
            &time[8..10]
        );
        let writable = request.action == DeliveryAction::Send;
        let file = File::options()
            .read(true)
            .write(writable)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(entry.path())
            .ok()?;
        let meta = file.metadata().ok()?;
        let origin = &request.delivery.origin;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.uid() != uid
            || meta.mode() & 0o077 != 0
            || !origin.valid()
            || meta.len() > 8 * 1024 * 1024
        {
            return None;
        }
        let mut prefix = vec![0; origin.bytes];
        file.read_exact_at(&mut prefix, 0).ok()?;
        (digest(&prefix) == origin.sha256 && Self::completed_origin(&prefix, thread)).then_some(
            Self {
                file,
                path,
                writable,
            },
        )
    }
}

impl Protocol {
    async fn resume(&mut self, thread: &str, path: &str) -> Option<String> {
        let info = self
            .call(
                2,
                "thread/resume",
                json!({
                    "threadId":thread,"cwd":"/repo","model":"gpt-5.4",
                    "sandbox":"read-only","approvalPolicy":"never"
                }),
            )
            .await?;
        let history = &info["thread"];
        let last = history["turns"].as_array()?.last()?;
        let previous = last["id"].as_str()?;
        if info["modelProvider"] != "offline"
            || info["model"] != "gpt-5.4"
            || info["sandbox"]["type"] != "readOnly"
            || info["approvalPolicy"] != "never"
            || info["cwd"] != "/repo"
            || history["id"] != thread
            || history["path"] != path
            || previous.is_empty()
            || last["status"] != "completed"
            || !last["items"]
                .as_array()?
                .iter()
                .any(|item| item["type"] == "userMessage")
        {
            return None;
        }
        Some(previous.to_owned())
    }

    async fn verify(&mut self, turn: &Turn, text: &str, previous: &str) -> Option<()> {
        loop {
            let frame = self.read().await?;
            let data = &frame["params"];
            if !frame["id"].is_null()
                || frame["method"] == "error"
                || data["item"]["type"] == "fileChange"
            {
                return None;
            }
            if frame["method"] == "turn/completed" {
                if data["threadId"] != turn.thread
                    || data["turn"]["id"] != turn.turn
                    || data["turn"]["status"] != "completed"
                {
                    return None;
                }
                let result = self
                    .call(
                        4,
                        "thread/read",
                        json!({"threadId":turn.thread,"includeTurns":true}),
                    )
                    .await?;
                return turn.received(&result, text, previous).then_some(());
            }
        }
    }
}

pub async fn deliver(
    git: &GitService,
    local: &WorktreePermit,
    request: &DeliveryRequest,
    generation: Option<u64>,
    binary: &File,
    state: &Path,
    port: u16,
) -> Option<()> {
    let message = &request.delivery;
    let submit = &message.submit;
    let operation = &submit.request_id;
    let probe = &request.probe;
    if !clowder_protocol::is_valid_chat_request_id(operation)
        || !clowder_protocol::is_valid_chat_request_id(&message.review)
        || !message.version.valid()
        || message.round == 0
        || message.authority == 0
        || !request.valid_generation()
        || message.revision == 0
        || submit != &ReviewDelivery::continuation(local, operation, &submit.text)
    {
        return None;
    }
    git.verify_probe(local, probe, generation)?;
    let thread = git.implementation_thread(request)?;
    let rollout = Rollout::open(state, &thread, request)?;
    let fingerprint = digest(&serde_json::to_vec(&(local, message, &thread)).ok()?);
    let journal = state.join(format!("delivery-{operation}"));
    let current = |dest| {
        (git.matches_project_input(local, probe, generation, &message.version, dest)?
            && git.implementation_thread(request)? == thread)
            .then_some(())
    };
    if request.action == DeliveryAction::Lookup {
        use std::io::Read;
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(journal)
            .ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut record = String::new();
        file.take(513).read_to_string(&mut record).ok()?;
        // Only pending deliveries reach this path. A durable receipt alone
        // cannot settle an operation against a replaced or changed checkout.
        review_ended(&record, operation, &fingerprint).then_some(())?;
        return current(None);
    }
    let path = state.join(format!("copy-{}", probe.request_id));
    fs::DirBuilder::new().mode(0o700).create(&path).ok()?;
    let copy = CopyDir(path);
    current(Some(copy.0.as_path()))?;
    let mut io = Protocol::connect(binary, &copy.0, port, &[], Some(&rollout)).await?;
    let previous = io.resume(&thread, &rollout.path).await?;
    if request.action == DeliveryAction::Inspect {
        return current(None);
    }
    let mut record = File::options()
        .create_new(true)
        .mode(0o600)
        .write(true)
        .open(&journal)
        .ok()?;
    fs::hard_link(&journal, state.join(format!("returned-{}", message.review))).ok()?;
    writeln!(record, "{operation} {fingerprint} {}", now()).ok()?;
    record.sync_all().ok()?;
    File::open(state).ok()?.sync_all().ok()?;
    current(None)?;
    let turn = io.start(thread.clone(), &submit.text).await?;
    io.verify(&turn, &submit.text, &previous).await?;
    drop(io.child.stdin.take());
    if !io.child.wait().await.ok()?.success() {
        return None;
    }
    rollout.file.sync_all().ok()?;
    current(None)?;
    writeln!(record, "{} {}", digest(turn.turn.as_bytes()), now()).ok()?;
    record.sync_all().ok()
}

impl Turn {
    fn received(&self, result: &Value, text: &str, previous: &str) -> bool {
        let history = &result["thread"];
        let Some([.., prior, last]) = history["turns"].as_array().map(Vec::as_slice) else {
            return false;
        };
        let Some(items) = last["items"].as_array() else {
            return false;
        };
        let mut messages = items.iter().filter(|item| item["type"] == "userMessage");
        let Some([content]) = messages
            .next()
            .and_then(|m| m["content"].as_array())
            .map(Vec::as_slice)
        else {
            return false;
        };
        history["id"] == self.thread
            && prior["id"] == previous
            && previous != self.turn
            && prior["status"] == "completed"
            && last["id"] == self.turn
            && last["status"] == "completed"
            && messages.next().is_none()
            && content["type"] == "text"
            && content["text"] == text
    }
}

#[test]
fn delivery_requires_the_new_turn_and_exact_message_on_the_original_thread() {
    let turn = Turn::new("implementation".into(), "sent".into());
    let mut readback = json!({"thread":{"id":"implementation","turns":[{"id":"first","status":"completed"},
        {"id":"sent","status":"completed","items":[{"type":"userMessage","content":[{"type":"text","text":"chosen"}]}]}]}});
    let verified = |data: &Value| turn.received(data, "chosen", "first");
    assert!(verified(&readback));
    for pointer in [
        "/thread/id",
        "/thread/turns/0/id",
        "/thread/turns/1/id",
        "/thread/turns/1/status",
        "/thread/turns/1/items/0/content/0/text",
    ] {
        let mut changed = readback.clone();
        *changed.pointer_mut(pointer).unwrap() = json!("changed");
        assert!(!verified(&changed), "{pointer}");
    }
    readback["thread"]["turns"]
        .as_array_mut()
        .unwrap()
        .remove(0);
    assert!(!verified(&readback));
}

#[test]
fn a_metadata_header_or_partial_turn_cannot_establish_an_original_thread() {
    let header = br#"{"type":"session_meta","payload":{"id":"original","model_provider":"offline","cwd":"/repo"}}
"#;
    let end = br#"{"type":"event_msg","payload":{"type":"task_complete"}}
"#;
    let user = br#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"first"}]}}
"#;
    let history = [header.as_slice(), user.as_slice(), end.as_slice()].concat();
    assert!(Rollout::completed_origin(&history, "original"));
    assert!(!Rollout::completed_origin(&history, "different"));
    assert!(!Rollout::completed_origin(header, "original"));
    assert!(!Rollout::completed_origin(
        &history[..history.len() - 1],
        "original"
    ));
}
