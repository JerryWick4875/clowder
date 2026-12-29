// The shared fake-server helper exposes more methods than this test binary uses.
#[allow(dead_code)]
mod support;

use clowder_daemon::chat::{ChatService, ChatStoreError};
use clowder_daemon::targets::{InstanceDef, current_system_account};
use clowder_protocol::{
    CHAT_ACK_TYPE, ChatReference, ChatSubmit, FileSessionBinding, GitDiffScope, ReferenceKind,
    canonical_chat_references,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use support::{FakeHandle, start_fake};
use tempfile::TempDir;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

const SERVER_GENERATION: u64 = 7;

fn effective_account() -> String {
    current_system_account().expect("effective OS account")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn script_for(work: &Path, base_url: &str) -> PathBuf {
    let script = work.join("fake-opencode-refs.sh");
    let body = format!(
        "#!/bin/sh\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
        base_url
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

struct ChatHarness {
    chat: Arc<ChatService>,
    project: PathBuf,
    canonical: PathBuf,
    state_dir: PathBuf,
    tx: UnboundedSender<Message>,
    rx: UnboundedReceiver<Message>,
    outbound_generation: u64,
    server_generation: u64,
    fake: FakeHandle,
}

async fn start_harness(work: &TempDir) -> ChatHarness {
    start_harness_with_git(work, PathBuf::from("/usr/bin/git")).await
}

async fn start_harness_with_git(work: &TempDir, git_binary: PathBuf) -> ChatHarness {
    let fake = start_fake().await;
    let state_dir = work.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let project = work.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let canonical = std::fs::canonicalize(&project).unwrap();
    let binary = script_for(work.path(), &fake.base_url());
    let definitions = vec![InstanceDef {
        id: "opencode-work".into(),
        tool: "opencode".into(),
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: Vec::new(),
        binary,
        root: work.path().join("instance-root"),
        allowed_directories: vec![work.path().to_path_buf()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(effective_account()),
    }];
    let (tx, rx) = mpsc::unbounded_channel();
    let chat = ChatService::new("env_pair", effective_account(), definitions, &state_dir)
        .unwrap()
        .with_git_binary(git_binary)
        .with_reference_verify_budget(Duration::from_secs(10));
    let outbound_generation =
        chat.attach_outbound_with_server_generation(tx.clone(), Some(SERVER_GENERATION));
    ChatHarness {
        chat: Arc::new(chat),
        project,
        canonical,
        state_dir,
        tx,
        rx,
        outbound_generation,
        server_generation: SERVER_GENERATION,
        fake,
    }
}

fn submit_with_references(
    request_id: &str,
    session_id: &str,
    directory: &Path,
    text: &str,
    allow_create_session: bool,
    references: Vec<ChatReference>,
) -> ChatSubmit {
    ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: request_id.into(),
        session_id: session_id.into(),
        environment_id: "env_pair".into(),
        instance_id: "opencode-work".into(),
        directory: directory.to_string_lossy().into_owned(),
        expected_system_account: Some(effective_account()),
        allow_create_session,
        provider_id: "litellm".into(),
        model_id: "glm--glm-5.4".into(),
        variant: "default".into(),
        text: text.into(),
        references,
    }
}

fn reference_binding(
    session_id: &str,
    root: &Path,
    generation: u64,
    account: &str,
    environment_id: &str,
) -> FileSessionBinding {
    FileSessionBinding {
        account: account.into(),
        session_id: session_id.into(),
        environment_id: environment_id.into(),
        instance_id: "opencode-work".into(),
        system_account: effective_account(),
        connection_generation: generation,
        root: root.to_string_lossy().into_owned(),
    }
}

fn file_ref(
    path: &str,
    digest: &str,
    session_id: &str,
    root: &Path,
    generation: u64,
) -> ChatReference {
    ChatReference {
        kind: ReferenceKind::File,
        path: path.into(),
        digest: digest.into(),
        binding: reference_binding(session_id, root, generation, "server-user", "env_pair"),
        diff_scope: None,
        baseline: None,
    }
}

fn diff_ref(
    path: &str,
    scope: GitDiffScope,
    digest: &str,
    session_id: &str,
    root: &Path,
    generation: u64,
) -> ChatReference {
    ChatReference {
        kind: ReferenceKind::Diff,
        path: path.into(),
        digest: digest.into(),
        binding: reference_binding(session_id, root, generation, "server-user", "env_pair"),
        diff_scope: Some(scope),
        baseline: Some(scope.baseline_str().into()),
    }
}

fn spawn_submit(chat: &Arc<ChatService>, tx: &UnboundedSender<Message>, submit: ChatSubmit) {
    let chat = Arc::clone(chat);
    let tx = tx.clone();
    tokio::spawn(async move {
        chat.handle_submit(submit, tx).await;
    });
}

async fn recv_ack(rx: &mut UnboundedReceiver<Message>, request_id: &str) -> Value {
    loop {
        let message = timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("chat frame timeout")
            .expect("chat channel closed");
        let Message::Text(text) = message else {
            continue;
        };
        let value: Value = serde_json::from_str(text.as_str()).unwrap();
        if value["type"] == json!(CHAT_ACK_TYPE) && value["request_id"] == json!(request_id) {
            return value;
        }
    }
}

async fn wait_prompts(fake: &FakeHandle, count: usize) -> Vec<(String, String)> {
    for _ in 0..400 {
        let prompts = fake.state.lock().unwrap().session_prompts.clone();
        if prompts.len() >= count {
            return prompts;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {count} prompt requests");
}

fn local_native(state_dir: &Path, session_id: &str) -> Option<String> {
    let db = rusqlite::Connection::open(state_dir.join("chat.sqlite")).ok()?;
    db.query_row(
        "SELECT native_session_id FROM chat_sessions WHERE clowder_session_id = ?1",
        rusqlite::params![session_id],
        |row| row.get(0),
    )
    .ok()
}

async fn wait_native(state_dir: &Path, session_id: &str) -> String {
    for _ in 0..200 {
        if let Some(native) = local_native(state_dir, session_id) {
            return native;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("native mapping not persisted for {session_id}");
}

async fn finish_prompt(fake: &FakeHandle, index: usize) {
    let prompts = wait_prompts(fake, index).await;
    let (native, inbox) = prompts[index - 1].clone();
    fake.send_event(json!({
        "type": "session.inbox.delivered",
        "id": format!("evt_refs_d_{index}"),
        "data": {"sessionID": native, "inboxID": inbox}
    }));
    fake.send_event(json!({
        "type": "session.execution.succeeded",
        "id": format!("evt_refs_done_{index}"),
        "data": {"sessionID": native}
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
}

async fn create_base_session(harness: &mut ChatHarness, session_id: &str) {
    let request_id = "req_ref_base_00000001";
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            request_id,
            session_id,
            &harness.canonical,
            "base turn",
            true,
            Vec::new(),
        ),
    );
    let ack = recv_ack(&mut harness.rx, request_id).await;
    assert_eq!(ack["ok"], json!(true), "{ack}");
    wait_native(&harness.state_dir, session_id).await;
    finish_prompt(&harness.fake, 1).await;
}

fn prompt_requests(fake: &FakeHandle) -> Vec<(String, String, Option<Value>)> {
    fake.requests()
        .into_iter()
        .filter(|(method, path, _)| method == "POST" && path.ends_with("/prompt"))
        .collect()
}

fn failed_request_error(state_dir: &Path, request_id: &str) -> Option<String> {
    let db = rusqlite::Connection::open(state_dir.join("chat.sqlite")).ok()?;
    db.query_row(
        "SELECT error FROM chat_requests WHERE request_id = ?1 AND status = 'failed'",
        rusqlite::params![request_id],
        |row| row.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
}

#[tokio::test]
async fn chat_reference_daemon_file_verify_prompt_text_unchanged_and_ack_loss_replay() {
    let work = TempDir::new().unwrap();
    let mut harness = start_harness(&work).await;
    let session_id = "clw_ref_file_ses_01";
    std::fs::write(harness.project.join("note.txt"), "hello file\n").unwrap();
    let digest = sha256_hex(b"hello file\n");
    create_base_session(&mut harness, session_id).await;
    let valid_ref = file_ref(
        "note.txt",
        &digest,
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    let text = "please inspect note.txt exactly";
    let request_id = "req_ref_file_turn_01";
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            request_id,
            session_id,
            &harness.canonical,
            text,
            false,
            vec![valid_ref.clone()],
        ),
    );
    let ack = recv_ack(&mut harness.rx, request_id).await;
    assert_eq!(ack["ok"], json!(true), "{ack}");
    wait_prompts(&harness.fake, 2).await;
    let prompts = prompt_requests(&harness.fake);
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[1].2.as_ref().unwrap()["text"], json!(text));
    let stored: String = {
        let db = rusqlite::Connection::open(harness.state_dir.join("chat.sqlite")).unwrap();
        db.query_row(
            "SELECT references_json FROM chat_requests WHERE request_id = ?1",
            [request_id],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert!(
        canonical_chat_references(std::slice::from_ref(&valid_ref))
            .unwrap()
            .1
            .len()
            > 2
    );
    assert!(stored.starts_with("[{"));
    assert!(stored.contains("\"note.txt\""));
    finish_prompt(&harness.fake, 2).await;

    // ACK loss / retransmit: persisted accepted request is replayed before any
    // online digest verification even though the file changed.
    std::fs::write(harness.project.join("note.txt"), "changed after ack\n").unwrap();
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            request_id,
            session_id,
            &harness.canonical,
            text,
            false,
            vec![valid_ref.clone()],
        ),
    );
    let replay_ack = recv_ack(&mut harness.rx, request_id).await;
    assert_eq!(replay_ack["ok"], json!(true), "{replay_ack}");
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(prompt_requests(&harness.fake).len(), 2);

    // Same request id with different references is a conflict, never a re-run.
    let changed_ref = file_ref(
        "note.txt",
        &sha256_hex(b"changed after ack\n"),
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            request_id,
            session_id,
            &harness.canonical,
            text,
            false,
            vec![changed_ref.clone()],
        ),
    );
    let conflict = recv_ack(&mut harness.rx, request_id).await;
    assert_eq!(conflict["ok"], json!(false));
    assert_eq!(conflict["error"], json!("request_conflict"));

    // New request with stale digest fails closed as request_conflict, not a
    // permanent session archive error, and the session still accepts a fresh ref.
    let stale_id = "req_ref_stale_0000001";
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            stale_id,
            session_id,
            &harness.canonical,
            "stale file",
            false,
            vec![valid_ref],
        ),
    );
    let stale_ack = recv_ack(&mut harness.rx, stale_id).await;
    assert_eq!(stale_ack["ok"], json!(false));
    assert_eq!(stale_ack["error"], json!("request_conflict"));
    assert_ne!(stale_ack["error"], json!("session_binding_changed"));
    assert_ne!(stale_ack["error"], json!("session_mapping_missing"));
    assert_eq!(
        failed_request_error(&harness.state_dir, stale_id).as_deref(),
        Some("request_conflict")
    );

    let fresh_id = "req_ref_fresh_0000001";
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            fresh_id,
            session_id,
            &harness.canonical,
            "fresh file",
            false,
            vec![changed_ref],
        ),
    );
    let fresh_ack = recv_ack(&mut harness.rx, fresh_id).await;
    assert_eq!(fresh_ack["ok"], json!(true), "{fresh_ack}");
    finish_prompt(&harness.fake, 3).await;
}

#[tokio::test]
async fn chat_reference_daemon_rejections_map_whitelist_and_never_archive_session() {
    let work = TempDir::new().unwrap();
    let mut harness = start_harness(&work).await;
    let session_id = "clw_ref_reject_ses_1";
    std::fs::write(harness.project.join("good.txt"), "good content\n").unwrap();
    std::fs::write(harness.project.join("binary.bin"), [0u8, 1, 2, 3]).unwrap();
    std::fs::write(
        harness.project.join("large.txt"),
        vec![b'a'; 512 * 1024 + 1],
    )
    .unwrap();
    std::fs::create_dir(harness.project.join("subdir")).unwrap();
    let link = harness.project.join("link.txt");
    std::os::unix::fs::symlink("good.txt", &link).unwrap();
    let perm = harness.project.join("perm.txt");
    std::fs::write(&perm, "no permission\n").unwrap();
    std::fs::set_permissions(&perm, std::fs::Permissions::from_mode(0o000)).unwrap();
    create_base_session(&mut harness, session_id).await;

    let good_digest = sha256_hex(b"good content\n");
    let other_digest = "a".repeat(64);
    let mut cases: Vec<(String, Vec<ChatReference>, &str)> = Vec::new();
    let mut unrecorded: Vec<String> = Vec::new();
    let mut case_id = 0usize;
    let mut next_id = || {
        case_id += 1;
        format!("req_ref_reject_{case_id:04}")
    };

    // Generation and binding mismatches are request_conflict.
    let req = next_id();
    let mut bad_gen = file_ref(
        "good.txt",
        &good_digest,
        session_id,
        &harness.canonical,
        harness.server_generation - 1,
    );
    bad_gen.binding.connection_generation = harness.server_generation - 1;
    cases.push((req, vec![bad_gen], "request_conflict"));

    let req = next_id();
    let mut bad_env = file_ref(
        "good.txt",
        &good_digest,
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    bad_env.binding.environment_id = "env_other".into();
    cases.push((req, vec![bad_env], "request_conflict"));

    let req = next_id();
    let mut bad_session = file_ref(
        "good.txt",
        &good_digest,
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    bad_session.binding.session_id = "clw_other_ses_0001".into();
    cases.push((req, vec![bad_session], "request_conflict"));

    let req = next_id();
    let mut bad_instance = file_ref(
        "good.txt",
        &good_digest,
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    bad_instance.binding.instance_id = "other-instance".into();
    cases.push((req, vec![bad_instance], "request_conflict"));

    let req = next_id();
    let mut bad_system_account = file_ref(
        "good.txt",
        &good_digest,
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    bad_system_account.binding.system_account = "other_os_account".into();
    cases.push((req, vec![bad_system_account], "request_conflict"));

    let req = next_id();
    let mut bad_root = file_ref(
        "good.txt",
        &good_digest,
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    bad_root.binding.root = "/tmp/other-root".into();
    cases.push((req, vec![bad_root], "request_conflict"));

    let req = next_id();
    let mut bad_account = file_ref(
        "good.txt",
        &good_digest,
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    bad_account.binding.account = "bad account".into();
    unrecorded.push(req.clone());
    cases.push((req, vec![bad_account], "invalid_request"));

    let req = next_id();
    let binary = file_ref(
        "binary.bin",
        &other_digest,
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    cases.push((req, vec![binary], "invalid_request"));

    let req = next_id();
    let truncated = file_ref(
        "large.txt",
        &other_digest,
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    cases.push((req, vec![truncated], "invalid_request"));

    let req = next_id();
    let symlink = file_ref(
        "link.txt",
        &other_digest,
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    cases.push((req, vec![symlink], "invalid_request"));

    let req = next_id();
    let non_regular = file_ref(
        "subdir",
        &other_digest,
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    cases.push((req, vec![non_regular], "invalid_request"));

    let req = next_id();
    let missing = file_ref(
        "missing.txt",
        &other_digest,
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    cases.push((req, vec![missing], "request_conflict"));

    if unsafe { libc::geteuid() } != 0 {
        let req = next_id();
        let permission = file_ref(
            "perm.txt",
            &other_digest,
            session_id,
            &harness.canonical,
            harness.server_generation,
        );
        cases.push((req, vec![permission], "invalid_request"));
    }

    let req = next_id();
    let duplicate_a = file_ref(
        "good.txt",
        &good_digest,
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    let mut duplicate_b = duplicate_a.clone();
    duplicate_b.digest = other_digest.clone();
    unrecorded.push(req.clone());
    cases.push((req, vec![duplicate_a, duplicate_b], "request_conflict"));

    for (request_id, references, expected) in cases {
        spawn_submit(
            &harness.chat,
            &harness.tx,
            submit_with_references(
                &request_id,
                session_id,
                &harness.canonical,
                "rejection case",
                false,
                references,
            ),
        );
        let ack = recv_ack(&mut harness.rx, &request_id).await;
        assert_eq!(ack["ok"], json!(false), "{request_id}: {ack}");
        assert_eq!(ack["error"], json!(expected), "{request_id}: {ack}");
        assert!(!matches!(
            ack["error"].as_str(),
            Some("session_binding_changed") | Some("session_mapping_missing")
        ));
        match failed_request_error(&harness.state_dir, &request_id) {
            Some(error) => {
                assert_eq!(error, expected);
                assert!(!matches!(
                    error.as_str(),
                    "session_binding_changed" | "session_mapping_missing"
                ));
            }
            None => {
                // Structurally invalid references are rejected before
                // persisting any synthetic failed row (S-05).
                assert!(
                    unrecorded.contains(&request_id),
                    "{request_id} unexpectedly missing failed row"
                );
                assert!(matches!(expected, "invalid_request" | "request_conflict"));
            }
        }
    }

    // Existing request with no references cannot be resubmitted with references.
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            "req_ref_base_00000001",
            session_id,
            &harness.canonical,
            "base turn",
            false,
            vec![file_ref(
                "good.txt",
                &good_digest,
                session_id,
                &harness.canonical,
                harness.server_generation,
            )],
        ),
    );
    let conflict = recv_ack(&mut harness.rx, "req_ref_base_00000001").await;
    assert_eq!(conflict["error"], json!("request_conflict"));

    // Missing server generation fails closed.
    let detached_generation = harness.outbound_generation;
    harness.chat.detach_outbound(detached_generation);
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            "req_ref_no_gen_000001",
            session_id,
            &harness.canonical,
            "detached generation",
            false,
            vec![file_ref(
                "good.txt",
                &good_digest,
                session_id,
                &harness.canonical,
                harness.server_generation,
            )],
        ),
    );
    let no_gen = recv_ack(&mut harness.rx, "req_ref_no_gen_000001").await;
    assert_eq!(no_gen["error"], json!("request_conflict"));

    // New session with references fails closed before adapter creation.
    let prompts_before = harness.fake.state.lock().unwrap().session_prompts.len();
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            "req_ref_new_ses_00001",
            "clw_ref_new_refs_0001",
            &harness.canonical,
            "new session refs",
            true,
            vec![file_ref(
                "good.txt",
                &good_digest,
                "clw_ref_new_refs_0001",
                &harness.canonical,
                harness.server_generation,
            )],
        ),
    );
    let new_session = recv_ack(&mut harness.rx, "req_ref_new_ses_00001").await;
    assert_eq!(new_session["error"], json!("request_conflict"));
    assert_eq!(
        harness.fake.state.lock().unwrap().session_prompts.len(),
        prompts_before
    );

    // Reattach a fresh generation; the same session still accepts a valid ref.
    let new_outbound = harness
        .chat
        .attach_outbound_with_server_generation(harness.tx.clone(), Some(8));
    harness.server_generation = 8;
    harness.outbound_generation = new_outbound;
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            "req_ref_after_0000001",
            session_id,
            &harness.canonical,
            "still usable",
            false,
            vec![file_ref(
                "good.txt",
                &good_digest,
                session_id,
                &harness.canonical,
                harness.server_generation,
            )],
        ),
    );
    let ok = recv_ack(&mut harness.rx, "req_ref_after_0000001").await;
    assert_eq!(ok["ok"], json!(true), "{ok}");
}

fn run_git(project: &Path, args: &[&str]) -> Vec<u8> {
    assert!(
        project.is_absolute(),
        "test git setup must use an absolute temp path: {}",
        project.display()
    );
    // Clear inherited Git state (GIT_DIR/GIT_WORK_TREE/GIT_INDEX_FILE/
    // GIT_OBJECT_DIRECTORY/GIT_COMMON_DIR/GIT_ALTERNATE_OBJECT_DIRECTORIES/
    // GIT_CONFIG_*/GIT_PREFIX and hook config) so tests started by a git hook
    // (for example pre-push) still create and operate on an isolated temp repo.
    let output = std::process::Command::new("/usr/bin/git")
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
        .current_dir(project)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {:?} in {} failed: {}{}",
        args,
        project.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn init_git_repo(project: &Path) {
    run_git(project, &["init", "-q"]);
    assert!(
        project.join(".git").is_dir(),
        "git init must create the isolated temp repository"
    );
    run_git(project, &["config", "user.email", "refs@example.test"]);
    run_git(project, &["config", "user.name", "Refs Test"]);
    std::fs::write(project.join("tracked.txt"), "line1\n").unwrap();
    run_git(project, &["add", "tracked.txt"]);
    run_git(project, &["commit", "-q", "-m", "initial"]);
}

#[tokio::test]
async fn chat_reference_daemon_diff_verify_git_scope_and_rejections() {
    let work = TempDir::new().unwrap();
    let mut harness = start_harness(&work).await;
    let session_id = "clw_ref_diff_ses_001";
    init_git_repo(&harness.project);
    std::fs::write(harness.project.join("tracked.txt"), "line2\n").unwrap();
    let unstaged_diff = run_git(
        &harness.project,
        &[
            "diff",
            "-M",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--ignore-submodules=dirty",
            "--",
        ],
    );
    let unstaged_text = String::from_utf8(unstaged_diff.clone()).unwrap();
    assert!(!unstaged_text.is_empty());
    let unstaged_digest = sha256_hex(&unstaged_diff);
    create_base_session(&mut harness, session_id).await;

    let diff = diff_ref(
        "",
        GitDiffScope::Unstaged,
        &unstaged_digest,
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    let request_id = "req_ref_diff_turn_01";
    let text = "review complete diff";
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            request_id,
            session_id,
            &harness.canonical,
            text,
            false,
            vec![diff.clone()],
        ),
    );
    let ack = recv_ack(&mut harness.rx, request_id).await;
    assert_eq!(ack["ok"], json!(true), "{ack}");
    wait_prompts(&harness.fake, 2).await;
    assert_eq!(
        prompt_requests(&harness.fake)[1].2.as_ref().unwrap()["text"],
        json!(text)
    );
    finish_prompt(&harness.fake, 2).await;

    // Stale diff digest => request_conflict.
    let stale = diff_ref(
        "",
        GitDiffScope::Unstaged,
        &sha256_hex(b"stale diff"),
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            "req_ref_diff_stale_1",
            session_id,
            &harness.canonical,
            "stale diff",
            false,
            vec![stale],
        ),
    );
    let stale_ack = recv_ack(&mut harness.rx, "req_ref_diff_stale_1").await;
    assert_eq!(stale_ack["error"], json!("request_conflict"));

    // Staged diff verifies with head_to_index baseline.
    run_git(&harness.project, &["add", "tracked.txt"]);
    let staged_diff = run_git(
        &harness.project,
        &[
            "diff",
            "--cached",
            "-M",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--ignore-submodules=dirty",
            "--",
        ],
    );
    let staged_digest = sha256_hex(&staged_diff);
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            "req_ref_diff_staged_1",
            session_id,
            &harness.canonical,
            "staged diff",
            false,
            vec![diff_ref(
                "",
                GitDiffScope::Staged,
                &staged_digest,
                session_id,
                &harness.canonical,
                harness.server_generation,
            )],
        ),
    );
    let staged_ack = recv_ack(&mut harness.rx, "req_ref_diff_staged_1").await;
    assert_eq!(staged_ack["ok"], json!(true), "{staged_ack}");
    finish_prompt(&harness.fake, 3).await;

    // Binary staged diff is rejected as invalid_request.
    std::fs::write(harness.project.join("binary.bin"), [0u8, 1, 2, 3]).unwrap();
    run_git(&harness.project, &["add", "binary.bin"]);
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            "req_ref_diff_bin_0001",
            session_id,
            &harness.canonical,
            "binary diff",
            false,
            vec![diff_ref(
                "binary.bin",
                GitDiffScope::Staged,
                &"b".repeat(64),
                session_id,
                &harness.canonical,
                harness.server_generation,
            )],
        ),
    );
    let bin_ack = recv_ack(&mut harness.rx, "req_ref_diff_bin_0001").await;
    assert_eq!(bin_ack["error"], json!("invalid_request"));

    // Forbidden Git config inclusion is rejected as invalid_request and never executed.
    let config = harness.project.join(".git/config");
    let mut cfg = std::fs::read_to_string(&config).unwrap();
    cfg.push_str("\n[include]\n\tpath = /etc/hosts\n");
    std::fs::write(&config, cfg).unwrap();
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            "req_ref_diff_cfg_0001",
            session_id,
            &harness.canonical,
            "forbidden config",
            false,
            vec![diff_ref(
                "",
                GitDiffScope::Unstaged,
                &sha256_hex(&unstaged_diff),
                session_id,
                &harness.canonical,
                harness.server_generation,
            )],
        ),
    );
    let cfg_ack = recv_ack(&mut harness.rx, "req_ref_diff_cfg_0001").await;
    assert_eq!(cfg_ack["error"], json!("invalid_request"));

    // Non-Git workspace diff maps to invalid_request.
    let not_repo = work.path().join("not-repo");
    std::fs::create_dir_all(&not_repo).unwrap();
    let not_repo = std::fs::canonicalize(&not_repo).unwrap();
    let not_repo_session = "clw_ref_notgit_ses_1";
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            "req_ref_notgit_base_1",
            not_repo_session,
            &not_repo,
            "base non git",
            true,
            Vec::new(),
        ),
    );
    let base_ack = recv_ack(&mut harness.rx, "req_ref_notgit_base_1").await;
    assert_eq!(base_ack["ok"], json!(true), "{base_ack}");
    wait_native(&harness.state_dir, not_repo_session).await;
    finish_prompt(&harness.fake, 4).await;
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            "req_ref_notgit_diff_1",
            not_repo_session,
            &not_repo,
            "non git diff",
            false,
            vec![diff_ref(
                "",
                GitDiffScope::Unstaged,
                &sha256_hex(b"anything"),
                not_repo_session,
                &not_repo,
                harness.server_generation,
            )],
        ),
    );
    let not_git_ack = recv_ack(&mut harness.rx, "req_ref_notgit_diff_1").await;
    assert_eq!(not_git_ack["error"], json!("invalid_request"));
}

#[tokio::test]
async fn chat_reference_daemon_missing_git_binary_maps_query_failed() {
    let work = TempDir::new().unwrap();
    let mut harness =
        start_harness_with_git(&work, PathBuf::from("/nonexistent/clowder-git")).await;
    let session_id = "clw_ref_nogit_ses_01";
    init_git_repo(&harness.project);
    std::fs::write(harness.project.join("tracked.txt"), "line2\n").unwrap();
    let diff = run_git(
        &harness.project,
        &[
            "diff",
            "-M",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--ignore-submodules=dirty",
            "--",
        ],
    );
    let digest = sha256_hex(&diff);
    create_base_session(&mut harness, session_id).await;
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            "req_ref_nogit_diff_1",
            session_id,
            &harness.canonical,
            "git unavailable diff",
            false,
            vec![diff_ref(
                "",
                GitDiffScope::Unstaged,
                &digest,
                session_id,
                &harness.canonical,
                harness.server_generation,
            )],
        ),
    );
    let ack = recv_ack(&mut harness.rx, "req_ref_nogit_diff_1").await;
    assert_eq!(ack["ok"], json!(false));
    assert_eq!(ack["error"], json!("query_failed"));
    assert_ne!(ack["error"], json!("session_binding_changed"));
    assert_ne!(ack["error"], json!("session_mapping_missing"));
}

#[tokio::test]
async fn chat_reference_daemon_invalid_frame_does_not_store_synthetic_empty_row() {
    let work = TempDir::new().unwrap();
    let mut harness = start_harness(&work).await;
    let session_id = "clw_ref_invalid_frame_1";
    std::fs::write(harness.project.join("good.txt"), "good content\n").unwrap();
    create_base_session(&mut harness, session_id).await;
    let malformed_id = "req_ref_malformed_001";
    let bad_ref = file_ref(
        "../escape.txt",
        &"a".repeat(64),
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            malformed_id,
            session_id,
            &harness.canonical,
            "malformed refs",
            false,
            vec![bad_ref],
        ),
    );
    let ack = recv_ack(&mut harness.rx, malformed_id).await;
    assert_eq!(ack["ok"], json!(false));
    assert_eq!(ack["error"], json!("invalid_request"));
    let rows: i64 = rusqlite::Connection::open(harness.state_dir.join("chat.sqlite"))
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM chat_requests WHERE request_id = ?1",
            [malformed_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        rows, 0,
        "invalid frame must not persist a synthetic failed row"
    );

    // Retransmitting the same request id with empty references must not replay
    // a synthetic invalid_request row; it is a fresh valid request.
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            malformed_id,
            session_id,
            &harness.canonical,
            "clean retransmit",
            false,
            Vec::new(),
        ),
    );
    let accepted = recv_ack(&mut harness.rx, malformed_id).await;
    assert_eq!(accepted["ok"], json!(true), "{accepted}");
    finish_prompt(&harness.fake, 2).await;

    // A malformed payload reusing an existing request id is a conflict and leaves
    // the persisted row untouched.
    let existing = file_ref(
        "../escape.txt",
        &"b".repeat(64),
        session_id,
        &harness.canonical,
        harness.server_generation,
    );
    spawn_submit(
        &harness.chat,
        &harness.tx,
        submit_with_references(
            malformed_id,
            session_id,
            &harness.canonical,
            "clean retransmit",
            false,
            vec![existing],
        ),
    );
    let conflict = recv_ack(&mut harness.rx, malformed_id).await;
    assert_eq!(conflict["error"], json!("request_conflict"));
}

#[tokio::test]
async fn chat_reference_daemon_schema_v5_assertions_and_old_future_rejection() {
    let work = TempDir::new().unwrap();
    let fresh = work.path().join("fresh");
    std::fs::create_dir_all(&fresh).unwrap();
    std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(0o700)).unwrap();
    drop(ChatService::new("env_pair", effective_account(), Vec::new(), &fresh).unwrap());
    let db_path = fresh.join("chat.sqlite");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 5);
    for table in ["chat_requests", "chat_sessions"] {
        let nullable: i64 = conn.query_row(
            "SELECT count(*) FROM pragma_table_info(?1) WHERE name='bot_memory' AND type='TEXT' AND [notnull]=0",
            [table], |r| r.get(0)
        ).unwrap();
        assert_eq!(nullable, 1);
    }
    let columns = conn
        .prepare("PRAGMA table_info(\"chat_requests\")")
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)? != 0,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let index = columns
        .iter()
        .position(|column| column.0 == "references_json")
        .expect("references_json column");
    assert_eq!(columns[index - 1].0, "text");
    assert_eq!(columns[index + 1].0, "status");
    assert_eq!(columns[index].1, "TEXT");
    assert!(columns[index].2, "references_json must be NOT NULL");
    assert!(
        columns[index].3.is_none(),
        "references_json must have no DEFAULT"
    );
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'chat_requests'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(sql.contains("references_json TEXT NOT NULL CHECK (length(references_json) <= 32768)"));
    assert!(!sql.contains("references_json TEXT NOT NULL DEFAULT"));
    let objects = conn
        .prepare(
            "SELECT type, name FROM sqlite_schema
             WHERE name NOT GLOB 'sqlite_*' ORDER BY name",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        objects,
        vec![
            ("table".into(), "chat_event_sequence".into()),
            ("table".into(), "chat_outbound_events".into()),
            ("table".into(), "chat_requests".into()),
            ("table".into(), "chat_session_buffers".into()),
            ("table".into(), "chat_sessions".into()),
            ("index".into(), "idx_chat_outbound_events_session".into()),
            ("index".into(), "idx_chat_requests_session".into()),
        ]
    );
    drop(conn);

    // Old v3 and future versions reject unchanged.
    for (name, version) in [("old-v3", 3), ("old-v4", 4), ("future-v6", 6)] {
        let dir = work.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("chat.sqlite");
        std::fs::copy(&db_path, &path).unwrap();
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.pragma_update(None, "user_version", version).unwrap();
        }
        let before = std::fs::read(&path).unwrap();
        assert_eq!(
            ChatService::new("env_pair", effective_account(), Vec::new(), &dir)
                .err()
                .unwrap(),
            ChatStoreError::UnsupportedSchema
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    // Missing column, missing CHECK, or DEFAULT on references_json are rejected untouched.
    let mutations = [
        (
            "missing-column",
            "PRAGMA writable_schema = ON;
             UPDATE sqlite_schema
             SET sql = replace(sql,
                 '    references_json TEXT NOT NULL CHECK (length(references_json) <= 32768),\n', '')
             WHERE type = 'table' AND name = 'chat_requests';
             PRAGMA writable_schema = OFF;",
        ),
        (
            "missing-check",
            "PRAGMA writable_schema = ON;
             UPDATE sqlite_schema
             SET sql = replace(sql, ' CHECK (length(references_json) <= 32768)', '')
             WHERE type = 'table' AND name = 'chat_requests';
             PRAGMA writable_schema = OFF;",
        ),
        (
            "added-default",
            "PRAGMA writable_schema = ON;
             UPDATE sqlite_schema
             SET sql = replace(sql,
                 'references_json TEXT NOT NULL CHECK',
                 'references_json TEXT NOT NULL DEFAULT ''[]'' CHECK')
             WHERE type = 'table' AND name = 'chat_requests';
             PRAGMA writable_schema = OFF;",
        ),
    ];
    for (name, sql) in mutations {
        let dir = work.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("chat.sqlite");
        std::fs::copy(&db_path, &path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(sql).unwrap();
        }
        let before = std::fs::read(&path).unwrap();
        assert_eq!(
            ChatService::new("env_pair", effective_account(), Vec::new(), &dir)
                .err()
                .unwrap(),
            ChatStoreError::InvalidSchema,
            "{name}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before, "{name}");
    }
}
