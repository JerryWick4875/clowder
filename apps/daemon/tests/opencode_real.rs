//! Isolated real OpenCode v2 acceptance run (double turn with the authorized LiteLLM GLM 5.4 model).
//!
//! Run with:
//!   cargo test -p clowder-daemon --test opencode_real -- --ignored --nocapture
//! optionally setting `OPENCODE_BIN` and passing authorized `LITELLM_API_KEY`/`LITELLM_BASE_URL` in the
//! process environment. The test creates unique temp XDG roots and a temp working directory, prints no
//! credentials or full configuration, and only manages the session it creates.

use clowder_daemon::opencode::{InstanceConfig, ModelSelection, OpenCodeAdapter, ToolState};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("clowder-{prefix}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
#[ignore = "requires an authorized local OpenCode v2.5.1 instance and LiteLLM GLM 5.4 credentials"]
async fn real_opencode_v2_two_turn_isolated() {
    let root = temp_dir("opencode-real");
    let instance_root = root.join("instance");
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let binary = std::env::var_os("OPENCODE_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("opencode"));
    let mut cfg = InstanceConfig::new(
        "real-isolated",
        binary,
        &instance_root,
        vec![work.clone()],
        ModelSelection::new("litellm", "glm--glm-5.4", "default"),
    );
    cfg.model_discovery_timeout = Duration::from_secs(30);
    cfg.turn_timeout = Duration::from_secs(180);

    let mut adapter = OpenCodeAdapter::new(cfg)
        .launch()
        .await
        .expect("launch isolated OpenCode serve");
    let report = adapter.report();
    assert!(
        report.version.starts_with("2."),
        "unexpected version {}",
        report.version
    );
    assert!(report.base_url.starts_with("http://127.0.0.1:"));
    let instance_dir = std::fs::canonicalize(&instance_root).unwrap();
    println!(
        "instance version={} pid={:?} loopback={} isolated_root={}",
        report.version,
        report.pid,
        report.base_url,
        instance_dir.display()
    );

    let session = adapter.create_session(&work).await.expect("create session");
    assert!(session.id.starts_with("ses_"));
    let model = session.model.as_ref().expect("session model");
    assert_eq!(model.provider_id, "litellm");
    assert_eq!(model.id, "glm--glm-5.4");
    assert_eq!(model.variant.as_deref(), Some("default"));
    let bound = session
        .location_directory
        .as_deref()
        .expect("session location");
    assert_eq!(
        std::fs::canonicalize(bound).unwrap(),
        std::fs::canonicalize(&work).unwrap(),
        "session directory must bind to the validated working directory"
    );

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let token1 = format!("T1-{}-{stamp}", std::process::id());
    let token2 = format!("T2-{}-{stamp}", std::process::id());

    let prompt1 = format!(
        "Use the write tool to create a file named probe-note.txt in the current working directory. The file must contain exactly one line: MARKER={token1}\nThen reply with exactly this text and nothing else: TURN1_OK {token1}"
    );
    let turn1 = adapter
        .run_turn(&session.id, &prompt1)
        .await
        .expect("turn1");
    assert!(turn1.is_success(), "turn1 status={:?}", turn1.status);
    assert_eq!(turn1.session_id, session.id);
    assert!(!turn1.inbox_id.is_empty());
    let text1 = turn1.final_text().expect("turn1 final text");
    assert!(
        text1.contains(&format!("TURN1_OK {token1}")),
        "turn1 text={text1}"
    );
    assert!(
        !turn1.final_texts.is_empty(),
        "turn1 must have completed text.ended"
    );
    assert!(
        turn1
            .final_texts
            .iter()
            .all(|t| !t.assistant_message_id.is_empty())
    );
    assert!(
        turn1
            .tools
            .iter()
            .any(|t| t.name.as_deref() == Some("write") && t.state == ToolState::Succeeded),
        "tools={:?}",
        turn1.tools
    );
    assert!(
        turn1.tools.iter().all(|t| t.state == ToolState::Succeeded),
        "no failed tools in turn1"
    );
    assert!(
        turn1
            .tools
            .iter()
            .all(|t| !t.id.is_empty() && !t.assistant_message_id.is_empty())
    );

    let file = work.join("probe-note.txt");
    let content = std::fs::read_to_string(&file).expect("probe-note.txt created");
    assert_eq!(content, format!("MARKER={token1}\n"));

    let prompt2 = format!(
        "Use the read tool to read probe-note.txt in the current working directory. Then reply with exactly this text and nothing else: TURN2_OK <the marker value from the file> {token2}"
    );
    let turn2 = adapter
        .run_turn(&session.id, &prompt2)
        .await
        .expect("turn2");
    assert!(turn2.is_success(), "turn2 status={:?}", turn2.status);
    assert_eq!(turn2.session_id, session.id);
    assert_ne!(
        turn1.inbox_id, turn2.inbox_id,
        "each turn has its own inbox/message id"
    );
    let text2 = turn2.final_text().expect("turn2 final text");
    assert!(
        text2.contains(&format!("TURN2_OK {token1} {token2}")),
        "turn2 text={text2}"
    );
    assert!(
        turn2
            .tools
            .iter()
            .any(|t| t.name.as_deref() == Some("read") && t.state == ToolState::Succeeded),
        "tools={:?}",
        turn2.tools
    );

    // Recovery from durable history must associate this turn's own user message/idle marker.
    let recovered1 = adapter
        .recover_turn(&session.id, &turn1.inbox_id)
        .await
        .expect("recover turn1");
    assert!(
        recovered1.is_success(),
        "recover1 status={:?}",
        recovered1.status
    );
    assert_eq!(recovered1.final_text(), Some(text1));
    let recovered2 = adapter
        .recover_turn(&session.id, &turn2.inbox_id)
        .await
        .expect("recover turn2");
    assert!(
        recovered2.is_success(),
        "recover2 status={:?}",
        recovered2.status
    );
    assert_eq!(recovered2.final_text(), Some(text2));

    let info = adapter
        .get_session(&session.id)
        .await
        .expect("session info");
    assert_eq!(info.outcome.as_deref(), Some("succeeded"));
    assert_eq!(info.model.as_ref().unwrap().id, "glm--glm-5.4");
    assert_eq!(
        std::fs::canonicalize(info.location_directory.as_deref().unwrap()).unwrap(),
        std::fs::canonicalize(&work).unwrap()
    );

    adapter.stop().await;
    println!(
        "REAL_OPENCODE_OK version={} session={} workdir={} turn1_inbox={} turn1_tools={} turn1_text_ended={} turn2_inbox={} turn2_tools={} turn2_text_ended={} file_bytes={} recovered=2",
        report.version,
        session.id,
        std::fs::canonicalize(&work).unwrap().display(),
        turn1.inbox_id,
        turn1.tools.len(),
        turn1.final_texts.len(),
        turn2.inbox_id,
        turn2.tools.len(),
        turn2.final_texts.len(),
        content.len()
    );
    let _ = std::fs::remove_dir_all(&root);
}
