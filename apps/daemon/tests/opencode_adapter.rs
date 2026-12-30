mod support;

use clowder_daemon::adapter::{
    AdapterCapabilities, AgentAdapter, ConfigOptionOverride, TurnRequest,
};
use clowder_daemon::chat::ChatService;
use clowder_daemon::delegation::DelegationService;
use clowder_daemon::opencode::*;
use clowder_daemon::targets::{InstanceDef, current_system_account};
use clowder_protocol::{CHAT_SUBMIT_TYPE, ChatSubmit, DelegationSubmit};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use support::{FakeHandle, FakeState, start_fake};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

fn fixture(name: &str) -> Value {
    let raw = match name {
        "native-two-turn" => {
            include_str!("../../../docs/research/opencode-v2/fixtures/native-two-turn.json")
        }
        "native-permission" => {
            include_str!("../../../docs/research/opencode-v2/fixtures/native-permission.json")
        }
        "native-question" => {
            include_str!("../../../docs/research/opencode-v2/fixtures/native-question.json")
        }
        "native-interrupt" => {
            include_str!("../../../docs/research/opencode-v2/fixtures/native-interrupt.json")
        }
        "native-reconnect" => {
            include_str!("../../../docs/research/opencode-v2/fixtures/native-reconnect.json")
        }
        _ => panic!("unknown fixture"),
    };
    serde_json::from_str(raw).unwrap()
}

fn glm_model() -> ModelSelection {
    // Public callers can still construct the original three-field selection.
    ModelSelection {
        provider_id: "litellm".into(),
        id: "glm--glm-5.4".into(),
        variant: "default".into(),
    }
}

fn make_cfg(root: &Path, work: &Path, model: ModelSelection) -> InstanceConfig {
    let mut cfg = InstanceConfig::new(
        "inst-test",
        "/nonexistent/opencode",
        root,
        vec![work.to_path_buf()],
        model,
    );
    cfg.model_discovery_timeout = Duration::from_millis(150);
    cfg.turn_timeout = Duration::from_secs(2);
    cfg.http_timeout = Duration::from_secs(1);
    cfg.prompt_timeout = Duration::from_secs(1);
    cfg.sse_ready_timeout = Duration::from_secs(1);
    cfg.launch_timeout = Duration::from_secs(2);
    cfg
}

#[tokio::test]
async fn opencode_public_session_rejects_empty_variant_without_delegation() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    let model = ModelSelection::new("litellm", "glm--glm-5.4", "");
    let cfg = make_cfg(&work.path().join("root"), work.path(), model.clone());
    let adapter = OpenCodeAdapter::connect_trusted(
        cfg,
        TrustedEndpoint {
            base_url: handle.base_url(),
            password: String::new(),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        adapter.create_session(work.path()).await,
        Err(AdapterError::InvalidModelSelection { .. })
    ));
    assert!(matches!(
        adapter.discover_model(work.path()).await,
        Err(AdapterError::InvalidModelSelection { .. })
    ));
    let request = clowder_daemon::adapter::SessionCreateRequest {
        directory: work.path().to_path_buf(),
        model,
        config_options: Vec::new(),
        mcp_injection: None,
    };
    assert!(matches!(
        AgentAdapter::create_session(&adapter, request).await,
        Err(AdapterError::InvalidModelSelection { .. })
    ));
    assert!(
        !handle
            .requests()
            .iter()
            .any(|(method, path, _)| method == "POST" && path == "/api/session")
    );
}

#[tokio::test]
async fn opencode_rejects_unsupported_per_turn_parameters() {
    let work = TempDir::new().unwrap();
    let adapter = OpenCodeAdapter::new(make_cfg(
        &work.path().join("root"),
        work.path(),
        glm_model(),
    ));

    let model_result = AgentAdapter::open_turn(
        &adapter,
        "session",
        TurnRequest {
            bot_prompt: None,
            text: "hello".into(),
            model: ModelSelection::new("other", "model", "default"),
            effort: None,
            config_options: Vec::new(),
        },
    )
    .await;
    assert!(matches!(
        model_result,
        Err(AdapterError::InvalidModelSelection { .. })
    ));

    let effort_result = AgentAdapter::open_turn(
        &adapter,
        "session",
        TurnRequest {
            bot_prompt: None,
            text: "hello".into(),
            model: glm_model(),
            effort: Some("high".into()),
            config_options: Vec::new(),
        },
    )
    .await;
    assert!(matches!(effort_result, Err(AdapterError::Unsupported(_))));

    let config_result = AgentAdapter::open_turn(
        &adapter,
        "session",
        TurnRequest {
            bot_prompt: None,
            text: "hello".into(),
            model: glm_model(),
            effort: None,
            config_options: vec![ConfigOptionOverride {
                id: "mode".into(),
                value: "safe".into(),
            }],
        },
    )
    .await;
    assert!(matches!(config_result, Err(AdapterError::Unsupported(_))));
}

fn opencode_chat(work: &TempDir, handle: &FakeHandle) -> Arc<ChatService> {
    let binary = work.path().join("fake-opencode-chat.sh");
    std::fs::write(
        &binary,
        format!(
            "#!/bin/sh\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
            handle.base_url()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let state_dir = work.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let project = work.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let account = current_system_account().unwrap();
    let def = InstanceDef {
        id: "opencode-work".into(),
        tool: "opencode".into(),
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: Vec::new(),
        binary,
        root: work.path().join("instance-root"),
        allowed_directories: vec![work.path().to_path_buf()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(account.clone()),
    };
    Arc::new(ChatService::new("env_opencode_variant", account, vec![def], &state_dir).unwrap())
}

#[tokio::test]
async fn chat_service_opencode_non_default_variant_completes_a_turn() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    handle.state.lock().unwrap().models["data"][0]["variants"] = json!(["high"]);

    let chat = opencode_chat(&work, &handle);
    let account = current_system_account().unwrap();
    let project = work.path().join("project");
    let (tx, mut rx) = mpsc::unbounded_channel();
    chat.attach_outbound_with_server_generation(tx.clone(), Some(1));
    let submit = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: CHAT_SUBMIT_TYPE.into(),
        request_id: "req_opencode_variant_0001".into(),
        session_id: "clw_opencode_variant".into(),
        environment_id: "env_opencode_variant".into(),
        instance_id: "opencode-work".into(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: Some(account),
        allow_create_session: true,
        provider_id: "litellm".into(),
        model_id: "glm--glm-5.4".into(),
        variant: "high".into(),
        text: "non-default variant turn".into(),

        references: Vec::new(),
    };
    tokio::spawn(std::sync::Arc::clone(&chat).handle_submit(submit, tx.clone()));

    let ack = loop {
        let Some(Message::Text(text)) = rx.recv().await else {
            panic!("chat output closed before ack")
        };
        let frame: Value = serde_json::from_str(text.as_str()).unwrap();
        if frame["type"] == json!("chat_ack") {
            break frame;
        }
    };
    assert_eq!(ack["ok"], json!(true));
    assert!(
        handle
            .wait_for(|state| !state.session_prompts.is_empty())
            .await
    );
    let (native_session_id, inbox_id) = handle.state.lock().unwrap().session_prompts[0].clone();
    handle.send_event(envelope(
        "session.inbox.delivered",
        Some("evt_variant_delivered"),
        json!({"sessionID": native_session_id, "inboxID": inbox_id}),
    ));
    handle.send_event(envelope(
        "session.execution.succeeded",
        Some("evt_variant_done"),
        json!({"sessionID": native_session_id}),
    ));
    let terminal = loop {
        let Some(Message::Text(text)) = rx.recv().await else {
            panic!("chat output closed before terminal")
        };
        let frame: Value = serde_json::from_str(text.as_str()).unwrap();
        if frame["type"] == json!("chat_event") && frame["event"]["kind"] == json!("terminal") {
            break frame;
        }
    };
    assert_eq!(terminal["event"]["status"], json!("succeeded"));
    chat.shutdown().await;
}

#[tokio::test]
async fn opencode_direct_default_ignores_delegation_like_request_ids() {
    verify_direct_continuation("default", false).await;
}

#[tokio::test]
async fn opencode_direct_high_restarts_with_same_request_id_as_supplement() {
    verify_direct_continuation("high", true).await;
}

async fn verify_direct_continuation(variant: &str, restart: bool) {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    handle.state.lock().unwrap().models["data"][0]["variants"] =
        if restart { json!(["high"]) } else { json!([]) };
    let mut chat = opencode_chat(&work, &handle);
    let (tx, mut rx) = mpsc::unbounded_channel();
    chat.attach_outbound_with_server_generation(tx.clone(), Some(1));
    let mut direct = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: CHAT_SUBMIT_TYPE.into(),
        request_id: "creq_0123456789abcdef01234567".into(),
        session_id: "ses_direct_default_0123456789".into(),
        environment_id: "env_opencode_variant".into(),
        instance_id: "opencode-work".into(),
        directory: work.path().join("project").to_string_lossy().into_owned(),
        expected_system_account: Some(current_system_account().unwrap()),
        allow_create_session: true,
        provider_id: "litellm".into(),
        model_id: "glm--glm-5.4".into(),
        variant: variant.into(),
        text: "direct".into(),
        references: Vec::new(),
    };
    for turn in 1..=2 {
        if restart && turn == 2 {
            chat.shutdown().await;
            drop(chat);
            chat = opencode_chat(&work, &handle);
            chat.attach_outbound_with_server_generation(tx.clone(), Some(2));
            handle.state.lock().unwrap().models["data"][0]["variants"] = json!(["low"]);
        }
        tokio::spawn(chat.clone().handle_submit(direct.clone(), tx.clone()));
        assert_eq!(next_frame(rx.recv()).await["ok"], true);
        assert!(
            handle
                .wait_for(|state| state.session_prompts.len() == turn)
                .await
        );
        let (sid, inbox) = handle.state.lock().unwrap().session_prompts[turn - 1].clone();
        handle.send_event(envelope(
            "session.inbox.delivered",
            Some(&format!("evt_direct_delivered_{turn}")),
            json!({"sessionID":sid,"inboxID":inbox}),
        ));
        handle.send_event(envelope(
            "session.execution.succeeded",
            Some(&format!("evt_direct_done_{turn}")),
            json!({"sessionID":sid}),
        ));
        loop {
            let event = next_frame(rx.recv()).await;
            if event["event"]["kind"] == "terminal" {
                assert_eq!(event["event"]["status"], "succeeded");
                break;
            }
        }
        direct.request_id = "req_qsup_0123456789abcdef01234567".into();
        direct.allow_create_session = false;
    }
    chat.shutdown().await;
}

fn opencode_child(work: &TempDir) -> DelegationSubmit {
    DelegationSubmit {
        manual_interactions: false,
        message_type: "delegation_submit".into(),
        delegation_id: "dlg_0123456789abcdef01234567".into(),
        child_request_id: "creq_0123456789abcdef0123456".into(),
        child_session_id: "ses_child0123456789abcdef012".into(),
        parent_session_id: "ses_parent0123456789abcdef01".into(),
        environment_id: "env_opencode_variant".into(),
        instance_id: "opencode-work".into(),
        directory: work.path().join("project").to_str().unwrap().into(),
        expected_system_account: current_system_account().unwrap(),
        connection_generation: 1,
        allow_create_session: true,
        provider_id: "litellm".into(),
        model_id: "glm--glm-5.4".into(),
        variant: String::new(),
        task_text: "delegation turn".into(),
        references: Vec::new(),
    }
}

async fn next_frame(receive: impl Future<Output = Option<Message>>) -> Value {
    let frame = tokio::time::timeout(Duration::from_secs(5), receive)
        .await
        .unwrap()
        .unwrap();
    serde_json::from_str(frame.to_text().unwrap()).unwrap()
}

fn delegation_service(
    chat: &Arc<ChatService>,
) -> (Arc<DelegationService>, mpsc::Receiver<Message>) {
    chat.set_instance_adapter_capabilities(
        "opencode-work",
        AdapterCapabilities {
            supports_delegation: true,
            supports_interrupt: true,
            ..Default::default()
        },
    );
    let (tx, rx) = mpsc::channel(16);
    let service = Arc::new(DelegationService::new(chat.clone(), Some(1), tx));
    (service, rx)
}

#[tokio::test]
async fn opencode_delegation_rejects_mismatched_targets_before_native_creation() {
    for (variants, variant, stale_model) in [
        (json!(["high"]), "", false),
        (json!(["default"]), "", false),
        (json!([]), "high", false),
        (json!([]), " ", false),
        (json!([]), "", true),
        (json!([{}]), "", false),
        (json!(["high"]), "default", false),
        (json!([]), "default", false),
        (json!(["high"]), "high", true),
        (json!(["high", {}]), "high", false),
        (json!(["high", "high"]), "high", false),
    ] {
        let work = TempDir::new().unwrap();
        let handle = start_fake().await;
        {
            let mut state = handle.state.lock().unwrap();
            let model = &mut state.models["data"][0];
            model["variants"] = variants.clone();
            if stale_model {
                model["id"] = json!("another-model");
            }
        }
        let chat = opencode_chat(&work, &handle);
        let (outbound, _events) = mpsc::unbounded_channel();
        chat.attach_outbound_with_server_generation(outbound, Some(1));
        let (service, mut rx) = delegation_service(&chat);
        let mut submit = opencode_child(&work);
        submit.variant = variant.into();
        service.spawn_submit(submit);
        let ack = next_frame(rx.recv()).await;
        assert_eq!(ack["ok"], false, "{variants:?} {variant:?}");
        assert_eq!(
            ack["error"],
            if variant == " " {
                "invalid_request"
            } else {
                "capability_unsupported"
            }
        );
        assert!(
            !handle
                .requests()
                .iter()
                .any(|(method, path, _)| method == "POST" && path == "/api/session")
        );
        assert!(handle.state.lock().unwrap().session_prompts.is_empty());
        service.disconnect().await;
        chat.shutdown().await;
    }
}

#[tokio::test]
async fn opencode_delegation_rechecks_catalog_after_creating_session() {
    for change in ["variants", "id", "error", "native_variant"] {
        let work = TempDir::new().unwrap();
        let handle = start_fake().await;
        let chat = opencode_chat(&work, &handle);
        let (outbound, _events) = mpsc::unbounded_channel();
        chat.attach_outbound_with_server_generation(outbound, Some(1));
        let (service, mut rx) = delegation_service(&chat);
        let submit = opencode_child(&work);
        let (entered, mut signal) = tokio::sync::watch::channel(false);
        let (release, gate) = tokio::sync::watch::channel(false);
        {
            let mut state = handle.state.lock().unwrap();
            state.models["data"][0]["variants"] = json!([]);
            state.session_create_gate = Some((entered, gate));
            if change == "native_variant" {
                state.session = json!({
                    "id":"ses_fake1",
                    "model":{"providerID":"litellm","id":"glm--glm-5.4","variant":{}},
                    "location":{"directory":submit.directory}
                });
                state.session_override = Some(json!({"data":state.session}));
            }
        }
        service.spawn_submit(submit);
        tokio::time::timeout(Duration::from_secs(5), signal.wait_for(|ready| *ready))
            .await
            .unwrap()
            .unwrap();
        {
            let mut state = handle.state.lock().unwrap();
            match change {
                "variants" => state.models["data"][0]["variants"] = json!(["high"]),
                "id" => state.models["data"][0]["id"] = json!("renamed"),
                "error" => state.models_status = 500,
                "native_variant" => {}
                _ => unreachable!(),
            }
        }
        release.send(true).unwrap();
        assert_eq!(next_frame(rx.recv()).await["ok"], false, "{change}");
        assert!(handle.state.lock().unwrap().session_prompts.is_empty());
        service.disconnect().await;
        chat.shutdown().await;
    }
}

#[tokio::test]
async fn opencode_delegation_uses_native_default_once_for_an_unparameterized_model() {
    verify_delegation_and_supplement(json!([]), "", "default", false).await;
}

#[tokio::test]
async fn opencode_delegation_preserves_explicit_variant_and_reuses_the_child_session() {
    verify_delegation_and_supplement(json!(["low", "high"]), "high", "high", false).await;
}

#[tokio::test]
async fn opencode_delegation_waits_for_the_explicit_default_to_be_advertised() {
    verify_delegation_and_supplement(json!([]), "default", "default", false).await;
}

#[tokio::test]
async fn opencode_restart_supplement_rechecks_explicit_and_empty_variants() {
    verify_delegation_and_supplement(json!(["low", "high"]), "high", "high", true).await;
    verify_delegation_and_supplement(json!([]), "", "default", true).await;
}

async fn verify_delegation_and_supplement(
    variants: Value,
    variant: &str,
    native: &str,
    restart: bool,
) {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    {
        let mut state = handle.state.lock().unwrap();
        state.models["data"][0]["variants"] = variants;
        // A provider alias must not shadow the exact catalog id.
        let mut alias = state.models["data"][0].clone();
        alias["id"] = json!("another-model");
        state.models["data"]
            .as_array_mut()
            .unwrap()
            .insert(0, alias);
    }
    let chat = opencode_chat(&work, &handle);
    let (outbound, events) = mpsc::unbounded_channel();
    chat.attach_outbound_with_server_generation(outbound.clone(), Some(1));
    let (service, mut rx) = delegation_service(&chat);
    let mut submit = opencode_child(&work);
    submit.variant = variant.into();
    service.spawn_submit(submit.clone());
    if variant == "default" {
        // A cold plugin can expose the model before its configured variants.
        assert!(
            handle
                .wait_for(|state| state
                    .requests
                    .iter()
                    .filter(|(method, path, _)| method == "GET" && path.starts_with("/api/model?"))
                    .count()
                    >= 2)
                .await
        );
        let mut state = handle.state.lock().unwrap();
        assert!(
            !state
                .requests
                .iter()
                .any(|(method, path, _)| method == "POST" && path == "/api/session")
        );
        state.models["data"][1]["variants"] = json!(["default"]);
    }
    let ack = next_frame(rx.recv()).await;
    assert_eq!(ack["ok"], true, "{ack}");
    assert_eq!(next_frame(rx.recv()).await["event"]["state"], "running");
    assert!(
        handle
            .wait_for(|state| !state.session_prompts.is_empty())
            .await
    );
    let (sid, inbox) = handle.state.lock().unwrap().session_prompts[0].clone();
    handle.send_event(envelope(
        "session.inbox.delivered",
        Some("evt_child_delivered"),
        json!({"sessionID": sid, "inboxID": inbox}),
    ));
    handle.send_event(envelope(
        "session.execution.succeeded",
        Some("evt_child_done"),
        json!({"sessionID": sid}),
    ));
    loop {
        let event = next_frame(rx.recv()).await;
        if event["event"]["kind"] == "terminal" {
            assert_eq!(event["event"]["state"], "succeeded");
            break;
        }
    }
    service.handle_submit(submit.clone()).await;
    assert_eq!(next_frame(rx.recv()).await, ack);
    let mut conflict = submit.clone();
    conflict.variant = if variant == "default" {
        String::new()
    } else {
        "default".into()
    };
    service.handle_submit(conflict).await;
    assert_eq!(next_frame(rx.recv()).await["error"], "request_key_conflict");
    let creates: Vec<_> = handle
        .requests()
        .into_iter()
        .filter(|(method, path, _)| method == "POST" && path == "/api/session")
        .collect();
    assert_eq!(creates.len(), 1);
    assert_eq!(
        creates[0].2.as_ref().unwrap()["model"],
        json!({"providerID":"litellm","id":"glm--glm-5.4","variant":native})
    );
    assert_eq!(handle.state.lock().unwrap().session_prompts.len(), 1);

    // A materialized supplement uses the original catalog binding via chat_submit.
    let mut next = ChatSubmit {
        bot_memory: None,
        delegation_generation: restart.then_some(2),
        bot_prompt: None,
        message_type: CHAT_SUBMIT_TYPE.into(),
        request_id: "req_qsup_0123456789abcdef01234567".into(),
        session_id: submit.child_session_id,
        environment_id: submit.environment_id,
        instance_id: submit.instance_id,
        directory: submit.directory,
        expected_system_account: Some(submit.expected_system_account),
        allow_create_session: false,
        provider_id: submit.provider_id,
        model_id: submit.model_id,
        variant: submit.variant,
        text: "supplement".into(),
        references: Vec::new(),
    };
    let (chat, outbound, mut events, service) = if restart {
        service.disconnect().await;
        chat.shutdown().await;
        drop(service);
        drop(chat);
        let chat = opencode_chat(&work, &handle);
        let (outbound, mut events) = mpsc::unbounded_channel();
        chat.attach_outbound_with_server_generation(outbound.clone(), Some(2));
        let mut create = next.clone();
        create.allow_create_session = true;
        chat.clone().handle_submit(create, outbound.clone()).await;
        assert_eq!(next_frame(events.recv()).await["error"], "invalid_request");
        let original = handle.state.lock().unwrap().models["data"][1]["variants"].clone();
        handle.state.lock().unwrap().models["data"][1]["variants"] = json!(["low"]);
        let mut stale = next.clone();
        stale.request_id = "req_qsup_restart_drift_01234567".into();
        tokio::spawn(chat.clone().handle_submit(stale, outbound.clone()));
        assert_eq!(next_frame(events.recv()).await["error"], "tool_unavailable");
        assert_eq!(handle.state.lock().unwrap().session_prompts.len(), 1);
        handle.state.lock().unwrap().models["data"][1]["variants"] = original;
        (chat, outbound, events, None)
    } else {
        (chat, outbound, events, Some(service))
    };
    if variant.is_empty() {
        handle.state.lock().unwrap().session["model"]["variant"] = json!({});
        let mut malformed = next.clone();
        malformed.request_id = "req_bad_native_variant_0123456789".into();
        tokio::spawn(chat.clone().handle_submit(malformed, outbound.clone()));
        assert_eq!(
            next_frame(events.recv()).await["error"],
            "session_binding_changed"
        );
        assert_eq!(handle.state.lock().unwrap().session_prompts.len(), 1);
        handle.state.lock().unwrap().session["model"]
            .as_object_mut()
            .unwrap()
            .remove("variant");
    }
    tokio::spawn(chat.clone().handle_submit(next.clone(), outbound.clone()));
    let ack = next_frame(events.recv()).await;
    assert_eq!(ack["ok"], true, "{ack}");
    assert!(
        handle
            .wait_for(|state| state.session_prompts.len() == 2)
            .await
    );
    let (next_sid, next_inbox) = handle.state.lock().unwrap().session_prompts[1].clone();
    assert_eq!(next_sid, sid);
    handle.send_event(envelope(
        "session.inbox.delivered",
        Some("evt_next_delivered"),
        json!({"sessionID":sid,"inboxID":next_inbox}),
    ));
    handle.send_event(envelope(
        "session.execution.succeeded",
        Some("evt_next_done"),
        json!({"sessionID":sid}),
    ));
    loop {
        let event = next_frame(events.recv()).await;
        if event["event"]["kind"] == "terminal" {
            assert_eq!(event["event"]["status"], "succeeded");
            break;
        }
    }
    {
        handle.state.lock().unwrap().models["data"][1]["variants"] = if variant.is_empty() {
            json!(["high"])
        } else {
            json!([])
        };
        let mut stale = next.clone();
        stale.request_id = "req_followup_1123456789abcdef0123456".into();
        tokio::spawn(chat.clone().handle_submit(stale, outbound.clone()));
        assert_eq!(next_frame(events.recv()).await["error"], "tool_unavailable");
    }
    if restart {
        chat.attach_outbound_with_server_generation(outbound.clone(), Some(3));
        chat.clone()
            .handle_submit(next.clone(), outbound.clone())
            .await;
        assert_eq!(next_frame(events.recv()).await["error"], "request_conflict");
        next.delegation_generation = Some(3);
        let mut conflict = next.clone();
        conflict.text.push('!');
        chat.clone().handle_submit(conflict, outbound.clone()).await;
        assert_eq!(next_frame(events.recv()).await["error"], "request_conflict");
    }
    // Original accepted requests must replay even after catalog drift.
    chat.clone()
        .handle_submit(next.clone(), outbound.clone())
        .await;
    assert_eq!(next_frame(events.recv()).await, ack);
    let mut direct = next;
    direct.delegation_generation = None;
    direct.variant.clear();
    direct.allow_create_session = true;
    direct.session_id = "clw_new_direct".into();
    direct.request_id = "req_direct_0123456789abcdef".into();
    chat.clone().handle_submit(direct, outbound).await;
    assert_eq!(next_frame(events.recv()).await["error"], "invalid_request");
    assert_eq!(handle.state.lock().unwrap().session_prompts.len(), 2);
    assert_eq!(
        handle
            .requests()
            .iter()
            .filter(|(method, path, _)| method == "POST" && path == "/api/session")
            .count(),
        1
    );
    if let Some(service) = service {
        service.disconnect().await;
    }
    chat.shutdown().await;
}

async fn trusted_adapter(work: &TempDir, handle: &FakeHandle) -> OpenCodeAdapter {
    let root = work.path().join("instance-root");
    let cfg = make_cfg(&root, work.path(), glm_model());
    OpenCodeAdapter::connect_trusted(
        cfg,
        TrustedEndpoint {
            base_url: handle.base_url(),
            password: "test-password".into(),
        },
    )
    .await
    .unwrap()
}

fn envelope(event_type: &str, id: Option<&str>, data: Value) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("type".into(), Value::String(event_type.into()));
    obj.insert("data".into(), data);
    if let Some(id) = id {
        obj.insert("id".into(), Value::String(id.into()));
    }
    Value::Object(obj)
}

#[test]
fn projected_research_events_are_not_accepted_as_native_envelopes() {
    // Research fixtures are field-projected; the native envelope requires type/data.
    let question = fixture("native-question");
    let projected = &question["answered"]["events"][0];
    assert!(parse_wire_envelope(projected).is_err());
    let wire = envelope(
        "form.created",
        Some("evt_1"),
        json!({"form": {"id": "frm_1", "sessionID": "ses_1", "title": "Questions", "fields": []}}),
    );
    assert!(parse_wire_envelope(&wire).is_ok());
}

#[test]
fn real_wire_form_created_options_keep_value_label_description_objects() {
    // Fixture is a sanitized projection of the #9 isolated probe events-raw.json
    // (only id/created/type/data.form fields), validated against OpenCode v2.5.1
    // packages/schema/src/form.ts Form.Option = { value, label, description? }.
    let raw =
        include_str!("../../../docs/research/opencode-v2/fixtures/native-form-created-wire.json");
    let doc: Value = serde_json::from_str(raw).unwrap();
    let note = doc["note"].as_str().unwrap();
    assert!(note.contains("events-raw.json"), "{note}");
    assert!(note.contains("packages/schema/src/form.ts"), "{note}");
    let wire = parse_wire_envelope(&doc["event"]).unwrap();
    let AdapterEvent::FormCreated(info) = normalize_event(&wire).unwrap() else {
        panic!("expected FormCreated")
    };
    assert_eq!(info.id, "frm_283c90905001ig1vpnPvdXW1Te");
    assert_eq!(info.session_id, "ses_d7c370c21ffefjiNpZgB1TsXGM");
    assert_eq!(info.title, "Questions");
    assert_eq!(info.metadata.as_ref().unwrap()["kind"], "question");
    let field = &info.fields[0];
    assert_eq!(field.key, "q0");
    assert_eq!(field.kind, "string");
    assert!(field.custom);
    assert_eq!(
        field.options,
        vec![
            FormOption {
                value: "red".into(),
                label: "red".into(),
                description: Some("The color red".into()),
            },
            FormOption {
                value: "blue".into(),
                label: "blue".into(),
                description: Some("The color blue".into()),
            },
        ]
    );
    // Projected bare-string options are not native wire and must be rejected.
    let bad = envelope(
        "form.created",
        None,
        json!({"form": {
            "id": "frm_bad", "sessionID": "ses_1", "title": "Questions",
            "fields": [{"key": "q0", "type": "string", "options": ["red", "blue"]}]
        }}),
    );
    let bad_wire = parse_wire_envelope(&bad).unwrap();
    assert!(matches!(
        normalize_event(&bad_wire),
        Err(AdapterError::Protocol(_))
    ));
}

#[test]
fn permission_wire_shape_keeps_raw_resources_and_maps_decisions() {
    let permission = fixture("native-permission");
    let req = &permission["allowOnce"]["permissionRequest"];
    let source = &permission["allowOnce"]["events"][2]["source"];
    let data = json!({
        "id": "per_1",
        "sessionID": "ses_perm",
        "action": req["action"],
        "resources": ["nested/probe-note.txt"],
        "save": req["save"],
        "source": source
    });
    let wire = parse_wire_envelope(&envelope("permission.asked", Some("evt_3"), data)).unwrap();
    let AdapterEvent::PermissionAsked(request) = normalize_event(&wire).unwrap() else {
        panic!()
    };
    assert_eq!(request.action, "read");
    // Raw request resource is preserved, not rewritten to a basename.
    assert_eq!(request.resources, vec!["nested/probe-note.txt"]);
    assert_eq!(
        request.source.as_ref().unwrap().tool_call_id,
        "call_fc4d2e6e1ab24d53b846241d"
    );
    assert_eq!(PermissionDecision::Once.as_str(), "once");
    assert_eq!(PermissionDecision::Always.as_str(), "always");
    assert_eq!(PermissionDecision::Reject.as_str(), "reject");

    let work = TempDir::new().unwrap();
    let nested = work.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(nested.join("probe-note.txt"), "x").unwrap();
    assert!(permission_in_scope(work.path(), &request));
    assert_eq!(
        resolve_resource_in_directory(work.path(), "nested/probe-note.txt").unwrap(),
        std::fs::canonicalize(nested.join("probe-note.txt")).unwrap()
    );
    // Traversal and absolute escapes are out of scope even if the target exists.
    assert!(resolve_resource_in_directory(work.path(), "../../etc/passwd").is_none());
    assert!(!permission_in_scope(
        work.path(),
        &PermissionRequest {
            resources: vec!["/etc/passwd".into()],
            ..request.clone()
        }
    ));

    // Wildcards are never explicit verifiable file paths.
    for pattern in [
        "*",
        "nested/*",
        "nested/?.txt",
        "nested/[ab].txt",
        "nested/{a,b}",
    ] {
        assert!(
            resolve_resource_in_directory(work.path(), pattern).is_none(),
            "wildcard {pattern} must not resolve"
        );
        assert!(
            !permission_in_scope(
                work.path(),
                &PermissionRequest {
                    action: "read".into(),
                    resources: vec![pattern.into()],
                    ..request.clone()
                }
            ),
            "wildcard {pattern} must not be in scope"
        );
    }
    // Unknown actions never get an in-scope hint.
    for action in ["shell", "bash", "future.magic"] {
        assert!(
            !permission_in_scope(
                work.path(),
                &PermissionRequest {
                    action: action.into(),
                    resources: vec!["nested/probe-note.txt".into()],
                    ..request.clone()
                }
            ),
            "unknown action {action} must not be in scope"
        );
    }
    // A new explicit file path under an existing real directory can be verified.
    assert!(resolve_resource_in_directory(work.path(), "nested/new.txt").is_some());
    assert!(permission_in_scope(
        work.path(),
        &PermissionRequest {
            action: "write".into(),
            resources: vec!["nested/new.txt".into()],
            ..request.clone()
        }
    ));
    #[cfg(unix)]
    {
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "x").unwrap();
        std::os::unix::fs::symlink(outside.path(), work.path().join("escape")).unwrap();
        std::os::unix::fs::symlink(work.path().join("missing"), work.path().join("dangling"))
            .unwrap();
        for escaped in [
            "escape",
            "escape/secret.txt",
            "escape/new.txt",
            "escape/../outside.txt",
            "dangling",
            "dangling/x",
            "missing/new.txt",
        ] {
            assert!(
                resolve_resource_in_directory(work.path(), escaped).is_none(),
                "symlink descendant {escaped} must not resolve"
            );
            assert!(
                !permission_in_scope(
                    work.path(),
                    &PermissionRequest {
                        action: "write".into(),
                        resources: vec![escaped.into()],
                        ..request.clone()
                    }
                ),
                "symlink descendant {escaped} must not be in scope"
            );
        }
    }
}

#[test]
fn execution_terminals_map_success_without_reason_failure_error_and_interrupt_reason() {
    let interrupt = fixture("native-interrupt");
    assert_eq!(interrupt["terminalReason"], "user");
    let ok = normalize_event(
        &parse_wire_envelope(&envelope(
            "session.execution.succeeded",
            None,
            json!({"sessionID": "ses_1"}),
        ))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        ok,
        AdapterEvent::ExecutionSucceeded {
            session_id: "ses_1".into()
        }
    );
    let failed = normalize_event(
        &parse_wire_envelope(&envelope(
            "session.execution.failed",
            None,
            json!({"sessionID": "ses_1", "error": {"type": "provider", "message": "quota"}}),
        ))
        .unwrap(),
    )
    .unwrap();
    match failed {
        AdapterEvent::ExecutionFailed { ref error, .. } => {
            assert_eq!(error.category, SafeErrorCategory::Provider);
            assert_eq!(error.http_status, None);
            assert!(!format!("{error:?}").contains("quota"));
        }
        other => panic!("expected ExecutionFailed, got {other:?}"),
    }
    let interrupted = normalize_event(
        &parse_wire_envelope(&envelope(
            "session.execution.interrupted",
            None,
            json!({"sessionID": "ses_1", "reason": interrupt["terminalReason"]}),
        ))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        interrupted,
        AdapterEvent::ExecutionInterrupted {
            session_id: "ses_1".into(),
            reason: "user".into()
        }
    );
    // interrupted requires reason.
    assert!(
        normalize_event(
            &parse_wire_envelope(&envelope(
                "session.execution.interrupted",
                None,
                json!({"sessionID": "ses_1"})
            ))
            .unwrap()
        )
        .is_err()
    );
    let unknown = normalize_event(
        &parse_wire_envelope(&envelope(
            "session.future.magic",
            None,
            json!({"sessionID": "ses_1"}),
        ))
        .unwrap(),
    )
    .unwrap();
    assert!(matches!(unknown, AdapterEvent::Unknown { .. }));
}

#[test]
fn two_turn_fixture_events_correlate_deltas_tools_ended_text_and_terminals() {
    let fixture = fixture("native-two-turn");
    let sid = fixture["session"]["id"].as_str().unwrap();
    for (turn_key, prompt_key) in [("turn1", "prompt"), ("turn2", "prompt")] {
        let turn = &fixture[turn_key];
        let inbox = turn[prompt_key]["inboxID"].as_str().unwrap();
        let mut acc = TurnAccumulator::default();
        for ev in turn["events"].as_array().unwrap() {
            let mut data = ev.as_object().unwrap().clone();
            let event_type = data.remove("type").unwrap().as_str().unwrap().to_string();
            let envelope_value =
                json!({"type": event_type, "data": Value::Object(data), "id": "evt_x"});
            let Ok(wire) = parse_wire_envelope(&envelope_value) else {
                continue;
            };
            let Ok(event) = normalize_event(&wire) else {
                continue;
            };
            acc.apply(sid, inbox, &event);
        }
        let status = acc.terminal_status().expect("terminal");
        assert!(status.is_success(), "{turn_key} status={status:?}");
        assert!(!acc.final_texts.is_empty(), "{turn_key} text.ended");
        assert!(!acc.deltas.is_empty(), "{turn_key} deltas");
        assert!(
            acc.tools.values().all(|t| t.name.is_some()),
            "{turn_key} tool names from input.started"
        );
        assert_eq!(acc.tools.len(), 1);
    }
}

#[tokio::test]
async fn trusted_loopback_errors_classify_version_login_and_unknown() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;

    // Version unsupported.
    handle.state.lock().unwrap().info = json!({"version": "1.9.0"});
    let err = OpenCodeAdapter::connect_trusted(
        make_cfg(&work.path().join("root"), work.path(), glm_model()),
        TrustedEndpoint {
            base_url: handle.base_url(),
            password: "pw".into(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(
        err,
        AdapterError::VersionUnsupported {
            found: "1.9.0".into()
        }
    );

    // Authentication rejected is login unavailable.
    handle.state.lock().unwrap().info = json!({"version": "2.5.1"});
    handle.state.lock().unwrap().info_status = 401;
    let err = OpenCodeAdapter::connect_trusted(
        make_cfg(&work.path().join("root"), work.path(), glm_model()),
        TrustedEndpoint {
            base_url: handle.base_url(),
            password: "pw".into(),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, AdapterError::LoginUnavailable(_)));

    // Server error is temporarily unverifiable/unknown.
    handle.state.lock().unwrap().info_status = 500;
    let err = OpenCodeAdapter::connect_trusted(
        make_cfg(&work.path().join("root"), work.path(), glm_model()),
        TrustedEndpoint {
            base_url: handle.base_url(),
            password: "pw".into(),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, AdapterError::Unknown(_)));

    // Non-loopback endpoint is refused.
    handle.state.lock().unwrap().info_status = 200;
    let err = OpenCodeAdapter::connect_trusted(
        make_cfg(&work.path().join("root"), work.path(), glm_model()),
        TrustedEndpoint {
            base_url: "http://10.0.0.5:9999".into(),
            password: "pw".into(),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, AdapterError::StartFailed(_)));
}

#[tokio::test]
async fn launch_identifies_not_installed_and_start_failed_without_secrets() {
    let work = TempDir::new().unwrap();
    let missing = make_cfg(&work.path().join("root-missing"), work.path(), glm_model());
    let err = OpenCodeAdapter::new(missing).launch().await.unwrap_err();
    assert_eq!(err, AdapterError::NotInstalled);

    let mut cfg = make_cfg(&work.path().join("root-false"), work.path(), glm_model());
    cfg.binary = "/bin/false".into();
    let err = OpenCodeAdapter::new(cfg).launch().await.unwrap_err();
    assert!(matches!(err, AdapterError::StartFailed(_)), "{err:?}");
    assert!(!err.to_string().contains("LITELLM"));
}

#[tokio::test]
async fn directory_must_be_absolute_existing_and_inside_allowed_root() {
    let work = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let handle = start_fake().await;
    let adapter = trusted_adapter(&work, &handle).await;

    let err = adapter
        .create_session(Path::new("relative/dir"))
        .await
        .unwrap_err();
    assert!(matches!(err, AdapterError::InvalidDirectory(_)));
    let err = adapter
        .create_session(&work.path().join("missing"))
        .await
        .unwrap_err();
    assert!(matches!(err, AdapterError::InvalidDirectory(_)));
    let err = adapter.create_session(outside.path()).await.unwrap_err();
    assert!(matches!(err, AdapterError::InvalidDirectory(_)));
    // A file is not a directory.
    let file = work.path().join("file.txt");
    std::fs::write(&file, "x").unwrap();
    let err = adapter.create_session(&file).await.unwrap_err();
    assert!(matches!(err, AdapterError::InvalidDirectory(_)));
    // No HTTP session creation happened for invalid directories.
    assert!(
        handle
            .requests()
            .iter()
            .all(|(_, p, _)| p != "/api/session")
    );

    let sub = work.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let session = adapter.create_session(&sub).await.unwrap();
    assert_eq!(session.id, "ses_fake1");
    let created = handle
        .requests()
        .into_iter()
        .find(|(m, p, _)| m == "POST" && p == "/api/session")
        .unwrap();
    let body = created.2.unwrap();
    assert_eq!(
        body["location"]["directory"],
        std::fs::canonicalize(&sub)
            .unwrap()
            .to_string_lossy()
            .as_ref()
    );
    assert_eq!(body["model"]["providerID"], "litellm");
    assert_eq!(body["model"]["id"], "glm--glm-5.4");
    assert_eq!(body["model"]["variant"], "default");
    assert!(
        body.get("title").is_none(),
        "adapter must not fabricate a title"
    );
}

#[tokio::test]
async fn model_catalog_must_offer_selected_model_and_variant_without_fallback() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;

    // Model missing but provider connected -> ModelUnavailable, not login.
    handle.state.lock().unwrap().models = json!({"data": []});
    let adapter = trusted_adapter(&work, &handle).await;
    let err = adapter.create_session(work.path()).await.unwrap_err();
    assert!(
        matches!(err, AdapterError::ModelUnavailable { .. }),
        "{err:?}"
    );
    assert!(
        handle
            .requests()
            .iter()
            .all(|(_, p, _)| p != "/api/session")
    );

    // No connection -> LoginUnavailable.
    handle.state.lock().unwrap().integrations =
        json!({"data": [{"id": "litellm", "name": "LiteLLM", "methods": [], "connections": []}]});
    let err = adapter.create_session(work.path()).await.unwrap_err();
    assert!(matches!(err, AdapterError::LoginUnavailable(_)), "{err:?}");

    // Catalog 500 -> Unknown / unverifiable.
    handle.state.lock().unwrap().models_status = 500;
    let err = adapter.create_session(work.path()).await.unwrap_err();
    assert!(matches!(err, AdapterError::Unknown(_)), "{err:?}");

    // Non-default variant on a model with variants=[] is rejected before session creation.
    handle.state.lock().unwrap().models_status = 200;
    handle.state.lock().unwrap().models = FakeState::default().models;
    handle.state.lock().unwrap().integrations = FakeState::default().integrations;
    handle.clear_requests();
    let root = work.path().join("root-variant");
    let cfg = make_cfg(
        &root,
        work.path(),
        ModelSelection::new("litellm", "glm--glm-5.4", "high"),
    );
    let adapter = OpenCodeAdapter::connect_trusted(
        cfg,
        TrustedEndpoint {
            base_url: handle.base_url(),
            password: "pw".into(),
        },
    )
    .await
    .unwrap();
    let err = adapter.create_session(work.path()).await.unwrap_err();
    assert!(
        matches!(err, AdapterError::InvalidModelSelection { .. }),
        "{err:?}"
    );
    assert!(
        handle
            .requests()
            .iter()
            .all(|(_, p, _)| p != "/api/session")
    );

    // Upstream selecting a different model is rejected, and the session is not tracked/owned.
    handle.state.lock().unwrap().session_override = Some(json!({"data": {
        "id": "ses_wrong",
        "model": {"providerID": "opencode", "id": "muse-ember-1.1-free", "variant": "default"},
        "location": {"directory": work.path().to_string_lossy()}
    }}));
    handle.clear_requests();
    let adapter = trusted_adapter(&work, &handle).await;
    let err = adapter.create_session(work.path()).await.unwrap_err();
    assert!(
        matches!(err, AdapterError::InvalidModelSelection { .. }),
        "{err:?}"
    );
    let err = adapter.prompt("ses_wrong", "hi").await.unwrap_err();
    assert_eq!(err, AdapterError::SessionNotOwned("ses_wrong".into()));
}

#[tokio::test]
async fn session_operations_refuse_unowned_sessions() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    let adapter = trusted_adapter(&work, &handle).await;
    handle.clear_requests();
    assert_eq!(
        adapter.prompt("ses_other", "hi").await.unwrap_err(),
        AdapterError::SessionNotOwned("ses_other".into())
    );
    assert_eq!(
        adapter.interrupt("ses_other").await.unwrap_err(),
        AdapterError::SessionNotOwned("ses_other".into())
    );
    assert!(matches!(
        adapter.list_permissions("ses_other").await,
        Err(AdapterError::SessionNotOwned(_))
    ));
    assert!(matches!(
        adapter.get_permission("ses_other", "per_1").await,
        Err(AdapterError::SessionNotOwned(_))
    ));
    assert!(matches!(
        adapter
            .reply_permission("ses_other", "per_1", PermissionDecision::Once, None)
            .await,
        Err(AdapterError::SessionNotOwned(_))
    ));
    assert!(matches!(
        adapter.history("ses_other").await,
        Err(AdapterError::SessionNotOwned(_))
    ));
    assert!(matches!(
        adapter.recover_turn("ses_other", "msg_1").await,
        Err(AdapterError::SessionNotOwned(_))
    ));
    assert!(handle.requests().is_empty());
}

#[tokio::test]
async fn run_turn_associates_events_and_requires_own_complete_terminal() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    let adapter = trusted_adapter(&work, &handle).await;
    let session = adapter.create_session(work.path()).await.unwrap();
    let adapter = Arc::new(adapter);
    handle.clear_requests();
    let a = Arc::clone(&adapter);
    let sid = session.id.clone();
    let task = tokio::spawn(async move { a.run_turn(&sid, "hello").await });
    assert!(
        handle
            .wait_for(|st| st
                .requests
                .iter()
                .any(|(m, p, _)| m == "POST" && p.ends_with("/prompt")))
            .await
    );

    // A stale terminal before this round's inbox delivery must not complete the turn.
    handle.send_event(envelope(
        "session.execution.succeeded",
        Some("evt_old"),
        json!({"sessionID": session.id}),
    ));
    handle.send_event(envelope(
        "session.inbox.enqueued",
        Some("evt_e"),
        json!({"sessionID": session.id, "inboxID": "msg_user_1"}),
    ));
    handle.send_event(envelope(
        "session.inbox.delivered",
        Some("evt_d"),
        json!({"sessionID": session.id, "inboxID": "msg_user_1"}),
    ));
    handle.send_event(envelope("session.text.delta", Some("evt_td"), json!({"sessionID": session.id, "assistantMessageID": "msg_a1", "ordinal": 0, "delta": "hel"})));
    handle.send_event(envelope("session.text.ended", Some("evt_te"), json!({"sessionID": session.id, "assistantMessageID": "msg_a1", "ordinal": 0, "text": "hello complete"})));
    handle.send_event(envelope("session.tool.input.started", Some("evt_ts"), json!({"sessionID": session.id, "assistantMessageID": "msg_a1", "id": "call_1", "name": "write"})));
    handle.send_event(envelope("session.tool.called", Some("evt_tc"), json!({"sessionID": session.id, "assistantMessageID": "msg_a1", "id": "call_1", "input": {"path": "a.txt"}, "executed": false})));
    handle.send_event(envelope("session.tool.success", Some("evt_tok"), json!({"sessionID": session.id, "assistantMessageID": "msg_a1", "id": "call_1", "content": [{"type": "text", "text": "ok"}]})));
    handle.send_event(envelope(
        "session.future.unknown",
        Some("evt_u"),
        json!({"sessionID": session.id}),
    ));
    handle.send_event(envelope(
        "session.execution.succeeded",
        Some("evt_done"),
        json!({"sessionID": session.id}),
    ));
    let result = task.await.unwrap().unwrap();
    assert!(result.is_success(), "{:?}", result.status);
    assert_eq!(result.inbox_id, "msg_user_1");
    assert_eq!(result.final_text(), Some("hello complete"));
    assert_eq!(result.deltas[0].delta, "hel");
    assert_eq!(result.tools[0].id, "call_1");
    assert_eq!(result.tools[0].name.as_deref(), Some("write"));
    assert_eq!(result.tools[0].state, ToolState::Succeeded);
    assert_eq!(
        result.unknown_events,
        vec!["session.future.unknown".to_string()]
    );
    drop(handle);
}

#[tokio::test]
async fn abrupt_disconnect_is_incomplete_without_auto_reply_and_history_checks_same_round() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    let adapter = trusted_adapter(&work, &handle).await;
    let session = adapter.create_session(work.path()).await.unwrap();
    // Divergent old round in history must never satisfy the new round.
    handle.state.lock().unwrap().history = json!({"data": [
        {"id": "msg_old_user", "type": "user", "text": "first"},
        {"id": "msg_old_a", "type": "assistant", "agent": "build", "model": {"providerID": "litellm", "id": "glm--glm-5.4"}, "content": [{"type": "text", "text": "old answer"}]},
        {"id": "msg_old_idle", "type": "idle", "outcome": "succeeded"}
    ], "cursor": {}});
    handle.clear_requests();
    let mut turn = adapter.open_turn(&session.id, "second").await.unwrap();
    let inbox_id = turn.inbox_id().to_owned();
    // The current-round user/inbox id is created by the fake server, not hardcoded by the test.
    let server_seq = handle.state.lock().unwrap().prompt_seq;
    assert_eq!(inbox_id, format!("msg_user_{server_seq}"));
    assert!(handle.wait_for_sse_writes(1).await);

    // A stale terminal before this round's inbox delivery must not complete the turn.
    handle.send_event(envelope(
        "session.execution.succeeded",
        Some("evt_stale"),
        json!({"sessionID": session.id}),
    ));
    handle.send_event(envelope(
        "session.inbox.delivered",
        Some("evt_delivered"),
        json!({"sessionID": session.id, "inboxID": inbox_id}),
    ));
    handle.send_event(envelope(
        "session.text.delta",
        Some("evt_delta"),
        json!({"sessionID": session.id, "assistantMessageID": "msg_a1", "ordinal": 0, "delta": "half"}),
    ));
    handle.send_event(envelope(
        "permission.asked",
        Some("evt_perm"),
        json!({"id": "per_1", "sessionID": session.id, "action": "read", "resources": ["probe-note.txt"], "save": ["*"]}),
    ));
    handle.send_event(envelope(
        "form.created",
        Some("evt_form"),
        json!({"form": {"id": "frm_1", "sessionID": session.id, "title": "Questions", "fields": [{"key": "q0", "type": "string", "title": "Q"}]}}),
    ));
    let mut saw_permission = false;
    let mut saw_form = false;
    while !(saw_permission && saw_form) {
        match next_turn_event(&mut turn).await {
            AdapterEvent::PermissionAsked(_) => saw_permission = true,
            AdapterEvent::FormCreated(_) => saw_form = true,
            _ => {}
        }
    }
    // Active abrupt close: TCP stream drops without terminating chunk or execution terminal.
    handle.abort_sse_connections();
    let err = loop {
        match tokio::time::timeout(Duration::from_secs(2), turn.next_event())
            .await
            .expect("timeout waiting for explicit disconnect")
        {
            Ok(Some(_)) => {}
            Ok(None) => panic!("expected explicit stream error, got clean EOF"),
            Err(e) => break e,
        }
    };
    assert!(matches!(err, AdapterError::Unknown(_)), "{err:?}");
    assert!(
        err.to_string().contains("disconnect"),
        "expected explicit disconnect error, got {err}"
    );
    // Adapter never automatically approved or replied to pending permission/form.
    assert!(
        handle.requests().iter().all(|(m, p, _)| !(m == "POST"
            && (p.contains("/permission/") || p.ends_with("/form/frm_1/reply")))),
        "unexpected automatic reply: {:?}",
        handle.requests()
    );
    assert!(
        handle
            .requests()
            .iter()
            .all(|(m, p, _)| !(m == "DELETE" && p.contains("/form/frm_1")))
    );
    let result = turn.finish(None);
    assert!(
        matches!(result.status, TurnStatus::Incomplete { .. }),
        "{:?}",
        result.status
    );
    assert!(!result.is_success());
    assert!(
        result.final_texts.is_empty(),
        "partial delta is not a final reply"
    );

    // Same-round history reconciliation uses this round's server-created user id.
    handle.state.lock().unwrap().history = json!({"data": [
        {"id": "msg_old_user", "type": "user", "text": "first"},
        {"id": "msg_old_a", "type": "assistant", "agent": "build", "model": {"providerID": "litellm", "id": "glm--glm-5.4"}, "content": [{"type": "text", "text": "old answer"}]},
        {"id": "msg_old_idle", "type": "idle", "outcome": "succeeded"},
        {"id": inbox_id.clone(), "type": "user", "text": "second"},
        {"id": "msg_a1", "type": "assistant", "agent": "build", "model": {"providerID": "litellm", "id": "glm--glm-5.4"}, "content": [{"type": "text", "text": "half"}]}
    ], "cursor": {}});
    let pending = adapter.recover_turn(&session.id, &inbox_id).await.unwrap();
    assert!(
        matches!(pending.status, TurnStatus::Incomplete { .. }),
        "{:?}",
        pending.status
    );
    assert!(pending.final_texts.is_empty());
    assert!(!pending.is_success());

    handle.state.lock().unwrap().history = json!({"data": [
        {"id": "msg_old_user", "type": "user", "text": "first"},
        {"id": "msg_old_a", "type": "assistant", "agent": "build", "model": {"providerID": "litellm", "id": "glm--glm-5.4"}, "content": [{"type": "text", "text": "old answer"}]},
        {"id": "msg_old_idle", "type": "idle", "outcome": "succeeded"},
        {"id": inbox_id.clone(), "type": "user", "text": "second"},
        {"id": "msg_a1", "type": "assistant", "agent": "build", "model": {"providerID": "litellm", "id": "glm--glm-5.4"}, "content": [{"type": "text", "text": "half"}]},
        {"id": "msg_cur_idle", "type": "idle", "outcome": "succeeded"}
    ], "cursor": {}});
    let recovered = adapter.recover_turn(&session.id, &inbox_id).await.unwrap();
    assert!(recovered.is_success(), "{:?}", recovered.status);
    assert_eq!(recovered.final_text(), Some("half"));
    let old = adapter
        .recover_turn(&session.id, "msg_old_user")
        .await
        .unwrap();
    assert!(old.is_success(), "{:?}", old.status);
    assert_eq!(old.final_text(), Some("old answer"));
    let missing = adapter
        .recover_turn(&session.id, "msg_unknown")
        .await
        .unwrap();
    assert!(!missing.is_success());
}

#[tokio::test]
async fn failed_interrupted_and_unknown_terminals_are_reported_distinctly() {
    for (event_type, data, expect_prefix) in [
        (
            "session.execution.failed",
            json!({
                "sessionID": "ses_fake1",
                "error": {
                    "type": "provider",
                    "message": "UPSTREAM_LEAK_EXEC_MSG",
                    "response": {
                        "status": 429,
                        "body": "UPSTREAM_LEAK_EXEC_BODY",
                        "headers": {"authorization": "Bearer UPSTREAM_LEAK_EXEC_HEADER"},
                        "url": "https://internal.example/UPSTREAM_LEAK_EXEC_URL"
                    }
                }
            }),
            "failed",
        ),
        (
            "session.execution.interrupted",
            json!({"sessionID": "ses_fake1", "reason": "user"}),
            "interrupted",
        ),
    ] {
        let work = TempDir::new().unwrap();
        let handle = start_fake().await;
        let adapter = trusted_adapter(&work, &handle).await;
        let session = adapter.create_session(work.path()).await.unwrap();
        let adapter = Arc::new(adapter);
        let a = Arc::clone(&adapter);
        let sid = session.id.clone();
        let task = tokio::spawn(async move { a.run_turn(&sid, "x").await });
        assert!(
            handle
                .wait_for(|st| st
                    .requests
                    .iter()
                    .any(|(m, p, _)| m == "POST" && p.ends_with("/prompt")))
                .await
        );
        handle.send_event(envelope(
            "session.inbox.enqueued",
            None,
            json!({"sessionID": session.id, "inboxID": "msg_user_1"}),
        ));
        handle.send_event(envelope(
            "session.inbox.delivered",
            None,
            json!({"sessionID": session.id, "inboxID": "msg_user_1"}),
        ));
        handle.send_event(envelope(event_type, None, data));
        let result = task.await.unwrap().unwrap();
        match (expect_prefix, &result.status) {
            ("failed", TurnStatus::Failed { error }) => {
                assert_eq!(error.category, SafeErrorCategory::RateLimited);
                assert_eq!(error.http_status, Some(429));
                let debug = format!("{:?}", result.status);
                assert!(!debug.contains("UPSTREAM_LEAK"), "{debug}");
            }
            ("interrupted", TurnStatus::Interrupted { reason }) => assert_eq!(reason, "user"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(!result.is_success());
    }
}

#[tokio::test]
async fn permission_and_form_routes_map_wire_shapes_and_never_auto_reply() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    let request = json!({
        "id": "per_1", "sessionID": "ses_fake1", "action": "read",
        "resources": ["probe-note.txt"], "save": ["*"],
        "source": {"type": "tool", "messageID": "msg_a1", "id": "call_1"}
    });
    let form_info = json!({
        "id": "frm_1", "sessionID": "ses_fake1", "title": "Questions",
        "metadata": {"kind": "question", "tool": {"messageID": "msg_a1", "id": "call_2"}},
        "fields": [{"key": "q0", "type": "string", "title": "Color", "required": true, "custom": false,
                    "options": [{"value": "red", "label": "Red"}, {"value": "blue", "label": "Blue"}]}]
    });
    {
        let mut st = handle.state.lock().unwrap();
        st.permissions = json!({"data": [request]});
        st.permission_detail = json!({"data": request});
        st.forms = json!({"data": [form_info]});
        st.form_detail = json!({"data": {
            "id": "frm_1", "sessionID": "ses_fake1", "title": "Questions",
            "fields": [{"key": "q0", "type": "string", "title": "Color", "required": true, "custom": false,
                        "options": [{"value": "red", "label": "Red"}, {"value": "blue", "label": "Blue"}]}],
            "state": {"status": "pending"}
        }});
    }
    let adapter = trusted_adapter(&work, &handle).await;
    let session = adapter.create_session(work.path()).await.unwrap();
    let sid = &session.id;
    handle.clear_requests();

    let list = adapter.list_permissions(sid).await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].resources, vec!["probe-note.txt".to_string()]);
    let detail = adapter.get_permission(sid, "per_1").await.unwrap();
    assert_eq!(detail.id, "per_1");
    // Swapped shapes must be rejected as protocol errors.
    handle.state.lock().unwrap().permission_detail = json!({"data": []});
    assert!(matches!(
        adapter.get_permission(sid, "per_1").await,
        Err(AdapterError::Protocol(_))
    ));
    handle.state.lock().unwrap().permission_detail = json!({"data": request});

    let forms = adapter.list_forms(sid).await.unwrap();
    assert_eq!(forms[0].fields[0].options[1].label, "Blue");
    let form_detail = adapter.get_form(sid, "frm_1").await.unwrap();
    assert!(matches!(form_detail.state, FormState::Pending));
    handle.state.lock().unwrap().form_detail = json!({"data": [form_info]});
    assert!(matches!(
        adapter.get_form(sid, "frm_1").await,
        Err(AdapterError::Protocol(_))
    ));
    handle.state.lock().unwrap().form_detail = json!({"data": {
        "id": "frm_1", "sessionID": "ses_fake1", "title": "Questions",
        "fields": [{"key": "q0", "type": "string", "title": "Color", "required": true, "custom": false,
                    "options": [{"value": "red", "label": "Red"}, {"value": "blue", "label": "Blue"}]}],
        "state": {"status": "pending"}
    }});

    // The last binding/detail read may race a turn ending or a changed
    // snapshot. Neither approval denial nor form cancellation may escape.
    use clowder_daemon::adapter::DelegatedInteraction;
    let mut changed = form_detail.info.clone();
    changed.fields[0].options[1].label = "changed".into();
    let mut changed_permission = detail.clone();
    changed_permission.resources = vec!["other".into()];
    let answer = serde_json::Map::from_iter([("q0".into(), json!("blue"))]);
    for (decision, active) in [
        (DelegatedInteraction::Reject(&detail, None), false),
        (
            DelegatedInteraction::Reject(&changed_permission, None),
            true,
        ),
        (DelegatedInteraction::Cancel(&form_detail.info, None), false),
        (DelegatedInteraction::Cancel(&changed, None), true),
        (
            DelegatedInteraction::Answer(&form_detail.info, answer.clone()),
            false,
        ),
        (DelegatedInteraction::Answer(&changed, answer), true),
    ] {
        assert_eq!(
            adapter
                .apply_delegated_interaction(decision, Box::pin(async move { active }))
                .await,
            Err(AdapterError::InteractionNotPending)
        );
    }
    assert!(
        handle
            .requests()
            .iter()
            .all(|(method, _, _)| method == "GET")
    );

    // Replying with the label instead of the corresponding value is rejected locally.
    let mut wrong = serde_json::Map::new();
    wrong.insert("q0".into(), json!("Blue"));
    assert!(matches!(
        adapter.reply_form(sid, "frm_1", wrong).await,
        Err(AdapterError::Protocol(_))
    ));
    assert!(
        handle
            .requests()
            .iter()
            .all(|(m, p, _)| !(m == "POST" && p.ends_with("/form/frm_1/reply"))),
        "invalid answer must not reach upstream"
    );
    let mut right = serde_json::Map::new();
    right.insert("q0".into(), json!("blue"));
    adapter.reply_form(sid, "frm_1", right).await.unwrap();
    adapter
        .cancel_form(sid, "frm_1", Some("cannot display here"))
        .await
        .unwrap();
    adapter
        .reply_permission(
            sid,
            "per_1",
            PermissionDecision::Reject,
            Some("user denied"),
        )
        .await
        .unwrap();
    adapter
        .reply_permission(sid, "per_1", PermissionDecision::Once, None)
        .await
        .unwrap();
    adapter
        .reply_permission(sid, "per_1", PermissionDecision::Always, None)
        .await
        .unwrap();

    let requests = handle.requests();
    let form_reply = requests
        .iter()
        .find(|(m, p, _)| m == "POST" && p.ends_with("/form/frm_1/reply"))
        .unwrap();
    assert_eq!(form_reply.2.as_ref().unwrap()["answer"]["q0"], "blue");
    let cancel = requests
        .iter()
        .find(|(m, p, _)| m == "DELETE" && p.contains("/form/frm_1"))
        .unwrap();
    assert!(
        cancel.1.contains("message=cannot%20display%20here"),
        "{}",
        cancel.1
    );
    let perm_replies: Vec<_> = requests
        .iter()
        .filter(|(m, p, _)| m == "POST" && p.ends_with("/reply") && p.contains("/permission/"))
        .collect();
    assert_eq!(perm_replies.len(), 3);
    assert_eq!(perm_replies[0].2.as_ref().unwrap()["decision"], "reject");
    assert_eq!(
        perm_replies[0].2.as_ref().unwrap()["message"],
        "user denied"
    );
    assert_eq!(perm_replies[1].2.as_ref().unwrap()["decision"], "once");
    assert_eq!(perm_replies[2].2.as_ref().unwrap()["decision"], "always");
    // No reply was sent until the caller explicitly decided.
    assert!(
        perm_replies
            .iter()
            .all(|(_, _, b)| b.as_ref().unwrap()["decision"] != "auto")
    );

    // Invalid preflight data is a local failure, whereas a 200 with an
    // error body after delivery must leave the action unconfirmed.
    handle.clear_requests();
    handle.state.lock().unwrap().interaction_write_status = 200;
    let cancel = || DelegatedInteraction::Cancel(&form_detail.info, None);
    assert!(matches!(
        adapter
            .apply_delegated_interaction(cancel(), Box::pin(async { true }))
            .await,
        Err(AdapterError::Unknown(_))
    ));
    handle.state.lock().unwrap().form_detail = json!({"data": []});
    assert!(matches!(
        adapter
            .apply_delegated_interaction(cancel(), Box::pin(async { true }))
            .await,
        Err(AdapterError::Protocol(_))
    ));
    assert_eq!(
        handle
            .requests()
            .iter()
            .filter(|(method, _, _)| method == "DELETE")
            .count(),
        1
    );

    // Interrupt response boolean is exact; idle false preserved.
    assert!(adapter.interrupt(sid).await.unwrap());
    handle.state.lock().unwrap().interrupt = json!({"interrupted": false});
    assert!(!adapter.interrupt(sid).await.unwrap());
}

#[tokio::test]
async fn run_turn_exposes_pending_approval_without_answering() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    let adapter = trusted_adapter(&work, &handle).await;
    let session = adapter.create_session(work.path()).await.unwrap();
    handle.clear_requests();
    let mut turn = adapter.open_turn(&session.id, "read file").await.unwrap();
    assert!(
        handle
            .wait_for(|st| st
                .requests
                .iter()
                .any(|(m, p, _)| m == "POST" && p.ends_with("/prompt")))
            .await
    );
    handle.send_event(envelope(
        "session.inbox.enqueued",
        None,
        json!({"sessionID": session.id, "inboxID": "msg_user_1"}),
    ));
    handle.send_event(envelope(
        "session.inbox.delivered",
        None,
        json!({"sessionID": session.id, "inboxID": "msg_user_1"}),
    ));
    handle.send_event(envelope("session.tool.input.started", None, json!({"sessionID": session.id, "assistantMessageID": "msg_a1", "id": "call_1", "name": "read"})));
    handle.send_event(envelope("session.tool.called", None, json!({"sessionID": session.id, "assistantMessageID": "msg_a1", "id": "call_1", "input": {"path": "probe-note.txt"}, "executed": false})));
    handle.send_event(envelope("permission.asked", None, json!({
        "id": "per_1", "sessionID": session.id, "action": "read", "resources": ["probe-note.txt"], "save": ["*"],
        "source": {"type": "tool", "messageID": "msg_a1", "id": "call_1"}
    })));
    let mut saw_permission = false;
    while !saw_permission {
        let ev = tokio::time::timeout(Duration::from_secs(2), turn.next_event())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if matches!(ev, AdapterEvent::PermissionAsked(_)) {
            saw_permission = true;
        }
    }
    assert!(
        turn.terminal().is_none(),
        "pending permission must not finish the turn"
    );
    // Adapter sent no automatic decision.
    assert!(
        handle
            .requests()
            .iter()
            .all(|(m, p, _)| !(m == "POST" && p.contains("/permission/")))
    );
    // Caller explicitly answers; then the round can finish.
    adapter
        .reply_permission(&session.id, "per_1", PermissionDecision::Once, None)
        .await
        .unwrap();
    handle.send_event(envelope(
        "permission.replied",
        None,
        json!({"sessionID": session.id, "requestID": "per_1", "reply": "once"}),
    ));
    handle.send_event(envelope("session.tool.success", None, json!({"sessionID": session.id, "assistantMessageID": "msg_a1", "id": "call_1", "content": [{"type": "text", "text": "ok"}]})));
    handle.send_event(envelope(
        "session.execution.succeeded",
        None,
        json!({"sessionID": session.id}),
    ));
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(2), turn.next_event())
            .await
            .unwrap()
            .unwrap();
        if ev.is_none() {
            panic!("stream closed");
        }
        if turn.terminal().is_some() {
            break;
        }
    }
    let result = turn.finish(None);
    assert!(result.is_success());
    assert_eq!(result.tools[0].id, "call_1");
    assert!(
        result.permissions.is_empty(),
        "replied permission is cleared"
    );
}

#[tokio::test]
async fn reconnect_fixture_history_recovery_requires_own_idle_marker() {
    let fixture = fixture("native-reconnect");
    let recovered = fixture["recoveredText"][0].as_str().unwrap();
    let user_id = fixture["messages"][0]["id"].as_str().unwrap();
    let assistant_tool_id = fixture["messages"][1]["id"].as_str().unwrap();
    let assistant_text_id = fixture["messages"][2]["id"].as_str().unwrap();
    let idle_id = fixture["messages"][3]["id"].as_str().unwrap();
    let history_wire = json!({"data": [
        {"id": user_id, "type": "user", "text": "shell test"},
        {"id": assistant_tool_id, "type": "assistant", "agent": "build", "model": {"providerID": "litellm", "id": "glm--glm-5.4"},
         "content": [{"type": "reasoning", "text": ""}, {"type": "tool", "id": "call_1", "name": "shell",
                      "state": {"status": "completed", "input": {"command": "sleep 5"}, "content": [{"type": "text", "text": "ok"}]}}]},
        {"id": assistant_text_id, "type": "assistant", "agent": "build", "model": {"providerID": "litellm", "id": "glm--glm-5.4"},
         "content": [{"type": "text", "text": recovered}]},
        {"id": idle_id, "type": "idle", "outcome": "succeeded"}
    ], "cursor": {}});

    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    handle.state.lock().unwrap().history = history_wire.clone();
    let adapter = trusted_adapter(&work, &handle).await;
    let session = adapter.create_session(work.path()).await.unwrap();
    let result = adapter.recover_turn(&session.id, user_id).await.unwrap();
    assert!(result.is_success());
    assert_eq!(result.final_text(), Some(recovered));
    assert_eq!(result.tools[0].id, "call_1");
    assert_eq!(result.tools[0].state, ToolState::Succeeded);

    // If the idle marker is removed (crash leaving dangling running tool), recovery is incomplete.
    let mut dangling = history_wire.clone();
    dangling["data"].as_array_mut().unwrap().pop();
    dangling["data"][1]["content"][1]["state"]["status"] = json!("running");
    handle.state.lock().unwrap().history = dangling;
    let result = adapter.recover_turn(&session.id, user_id).await.unwrap();
    assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
    assert!(!result.is_success());
}

fn event_session_id(event: &AdapterEvent) -> Option<&str> {
    match event {
        AdapterEvent::Connected { .. } => None,
        AdapterEvent::InboxEnqueued { session_id, .. }
        | AdapterEvent::InboxDelivered { session_id, .. }
        | AdapterEvent::ExecutionStarted { session_id }
        | AdapterEvent::ExecutionSucceeded { session_id }
        | AdapterEvent::ExecutionFailed { session_id, .. }
        | AdapterEvent::ExecutionInterrupted { session_id, .. }
        | AdapterEvent::TextDelta { session_id, .. }
        | AdapterEvent::TextEnded { session_id, .. }
        | AdapterEvent::ToolInputStarted { session_id, .. }
        | AdapterEvent::ToolCalled { session_id, .. }
        | AdapterEvent::ToolSuccess { session_id, .. }
        | AdapterEvent::ToolFailed { session_id, .. }
        | AdapterEvent::PermissionReplied { session_id, .. }
        | AdapterEvent::FormReplied { session_id, .. }
        | AdapterEvent::FormCancelled { session_id, .. } => Some(session_id),
        AdapterEvent::PermissionAsked(request) => Some(&request.session_id),
        AdapterEvent::FormCreated(form) => Some(&form.session_id),
        AdapterEvent::Unknown { session_id, .. } | AdapterEvent::Ignored { session_id, .. } => {
            session_id.as_deref()
        }
    }
}

async fn next_turn_event(turn: &mut ActiveTurn) -> AdapterEvent {
    let ev = tokio::time::timeout(Duration::from_secs(2), turn.next_event())
        .await
        .expect("event timeout")
        .expect("event stream error");
    ev.expect("unexpected stream close")
}

#[tokio::test]
async fn sse_preserves_utf8_split_inside_character_across_http_chunks() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    let adapter = trusted_adapter(&work, &handle).await;
    let session = adapter.create_session(work.path()).await.unwrap();
    let mut turn = adapter.open_turn(&session.id, "中文").await.unwrap();
    assert!(handle.wait_for_sse_writes(1).await);
    handle.send_event(envelope(
        "session.inbox.delivered",
        None,
        json!({"sessionID": session.id, "inboxID": "msg_user_1"}),
    ));
    let text = "你好，世界";
    let ended = envelope(
        "session.text.ended",
        Some("evt_te"),
        json!({
            "sessionID": session.id,
            "assistantMessageID": "msg_a1",
            "ordinal": 0,
            "text": text
        }),
    );
    let frame = format!("id: evt_te\ndata: {ended}\n\n").into_bytes();
    let needle = "你".as_bytes();
    let pos = frame
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("Chinese character present");
    handle.send_chunks(vec![frame[..pos + 1].to_vec(), frame[pos + 1..].to_vec()]);
    handle.send_event(envelope(
        "session.execution.succeeded",
        Some("evt_done"),
        json!({"sessionID": session.id}),
    ));
    loop {
        next_turn_event(&mut turn).await;
        if turn.terminal().is_some() {
            break;
        }
    }
    let result = turn.finish(None);
    assert!(result.is_success(), "{:?}", result.status);
    assert_eq!(result.final_text(), Some(text));
}

#[tokio::test]
async fn sse_supports_crlf_and_eof_trailing_frame() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    let adapter = trusted_adapter(&work, &handle).await;
    let session = adapter.create_session(work.path()).await.unwrap();
    let mut turn = adapter.open_turn(&session.id, "tail").await.unwrap();
    assert!(handle.wait_for_sse_writes(1).await);
    let delivered = envelope(
        "session.inbox.delivered",
        None,
        json!({"sessionID": session.id, "inboxID": "msg_user_1"}),
    );
    handle.send_raw_frame(format!("data: {delivered}\r\n\r\n").into_bytes());
    let ended = envelope(
        "session.text.ended",
        None,
        json!({
            "sessionID": session.id,
            "assistantMessageID": "msg_a1",
            "ordinal": 0,
            "text": "尾帧"
        }),
    );
    let succeeded = envelope(
        "session.execution.succeeded",
        None,
        json!({"sessionID": session.id}),
    );
    // One chunk contains a complete frame followed by a final frame with no blank-line
    // terminator; both must be processed at EOF without losing the trailing frame.
    let mut combined = format!("data: {ended}\r\n\r\n").into_bytes();
    combined.extend_from_slice(format!("data: {succeeded}").as_bytes());
    handle.send_raw_frame(combined);
    assert!(
        handle.wait_for_sse_writes(3).await,
        "delivered+ended+tail written"
    );
    handle.shutdown();
    loop {
        next_turn_event(&mut turn).await;
        if turn.terminal().is_some() {
            break;
        }
    }
    let result = turn.finish(None);
    assert!(result.is_success(), "{:?}", result.status);
    assert_eq!(result.final_text(), Some("尾帧"));
}

#[tokio::test]
async fn sse_rejects_invalid_utf8_and_oversized_frames() {
    // Invalid UTF-8.
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    let adapter = trusted_adapter(&work, &handle).await;
    let session = adapter.create_session(work.path()).await.unwrap();
    let mut turn = adapter.open_turn(&session.id, "bad").await.unwrap();
    assert!(handle.wait_for_sse_writes(1).await);
    handle.send_event(envelope(
        "session.inbox.delivered",
        None,
        json!({"sessionID": session.id, "inboxID": "msg_user_1"}),
    ));
    let mut bad =
        b"data: {\"type\":\"session.execution.succeeded\",\"data\":{\"sessionID\":\"".to_vec();
    bad.extend_from_slice(session.id.as_bytes());
    bad.extend_from_slice(b"\",\"bad\":\"");
    bad.push(0xff);
    bad.extend_from_slice(b"\"}}\n\n");
    handle.send_raw_frame(bad);
    let err = loop {
        match tokio::time::timeout(Duration::from_secs(2), turn.next_event())
            .await
            .expect("timeout waiting for protocol error")
        {
            Ok(Some(_)) => {}
            Ok(None) => panic!("stream closed without protocol error"),
            Err(e) => break e,
        }
    };
    assert!(matches!(err, AdapterError::Protocol(_)), "{err:?}");
    let result = turn.finish(None);
    assert!(
        matches!(result.status, TurnStatus::Incomplete { .. }),
        "{:?}",
        result.status
    );

    // Oversized frame/field.
    let work2 = TempDir::new().unwrap();
    let handle2 = start_fake().await;
    let adapter2 = trusted_adapter(&work2, &handle2).await;
    let session2 = adapter2.create_session(work2.path()).await.unwrap();
    let mut turn2 = adapter2.open_turn(&session2.id, "large").await.unwrap();
    assert!(handle2.wait_for_sse_writes(1).await);
    let mut huge = b"data: ".to_vec();
    huge.extend(std::iter::repeat_n(b'x', 2 * 1024 * 1024));
    handle2.send_raw_frame(huge);
    let err = loop {
        match tokio::time::timeout(Duration::from_secs(2), turn2.next_event())
            .await
            .expect("timeout waiting for size error")
        {
            Ok(Some(_)) => {}
            Ok(None) => panic!("stream closed without size error"),
            Err(e) => break e,
        }
    };
    assert!(
        matches!(err, AdapterError::Protocol(_)),
        "expected protocol error, got {err:?}"
    );
}

#[tokio::test]
async fn loopback_redirects_are_not_followed_by_control_plane_or_sse() {
    let work = TempDir::new().unwrap();
    let allowed = start_fake().await;
    let forbidden = start_fake().await;

    allowed.state.lock().unwrap().redirects.insert(
        "/api/info".into(),
        format!("{}/api/info", forbidden.base_url()),
    );
    let err = OpenCodeAdapter::connect_trusted(
        make_cfg(&work.path().join("root"), work.path(), glm_model()),
        TrustedEndpoint {
            base_url: allowed.base_url(),
            password: "pw".into(),
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, AdapterError::Unknown(_)),
        "redirect must fail closed: {err:?}"
    );
    assert!(
        forbidden.requests().is_empty(),
        "control-plane redirect must not leave the configured endpoint"
    );

    allowed.state.lock().unwrap().redirects.clear();
    let adapter = trusted_adapter(&work, &allowed).await;
    let session = adapter.create_session(work.path()).await.unwrap();
    allowed.state.lock().unwrap().redirects.insert(
        "/api/event".into(),
        format!("{}/api/event", forbidden.base_url()),
    );
    allowed.clear_requests();
    forbidden.clear_requests();
    let err = adapter.open_turn(&session.id, "hi").await.err().unwrap();
    assert!(
        matches!(err, AdapterError::Unknown(_)),
        "SSE redirect must fail closed: {err:?}"
    );
    assert!(
        forbidden.requests().is_empty(),
        "SSE redirect must not leave the configured endpoint"
    );
    assert!(
        allowed
            .requests()
            .iter()
            .all(|(_, p, _)| !p.ends_with("/prompt"))
    );
}

#[tokio::test]
async fn authorized_stub_receives_credentials_and_debug_redacts_password() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    let endpoint = TrustedEndpoint {
        base_url: handle.base_url(),
        password: "super-secret-pw".into(),
    };
    let debug = format!("{endpoint:?}");
    assert!(!debug.contains("super-secret-pw"), "{debug}");
    let adapter = OpenCodeAdapter::connect_trusted(
        make_cfg(&work.path().join("root"), work.path(), glm_model()),
        endpoint,
    )
    .await
    .unwrap();
    let adapter_debug = format!("{adapter:?}");
    assert!(
        !adapter_debug.contains("super-secret-pw"),
        "{adapter_debug}"
    );
    let expected = "Basic b3BlbmNvZGU6c3VwZXItc2VjcmV0LXB3";
    let auths = handle.state.lock().unwrap().authorizations.clone();
    assert!(!auths.is_empty());
    assert!(
        auths.iter().all(|a| a.as_deref() == Some(expected)),
        "authorized stub must receive Basic auth: {auths:?}"
    );
}

#[cfg(unix)]
const SYNTHETIC_LITELLM_KEY: &str = "test-only-synthetic-key";
#[cfg(unix)]
const SYNTHETIC_LITELLM_BASE_URL: &str = "http://127.0.0.1:9/test-only-synthetic-base";

#[cfg(unix)]
#[tokio::test]
#[ignore = "run with isolated synthetic env by launch_passes_credentials_to_child_but_failure_output_is_safe"]
async fn launch_credentials_child_fixture() {
    use std::os::unix::fs::PermissionsExt;
    assert!(
        std::env::var("LITELLM_API_KEY").ok().as_deref() == Some(SYNTHETIC_LITELLM_KEY),
        "isolated child missing synthetic key"
    );
    assert!(
        std::env::var("LITELLM_BASE_URL").ok().as_deref() == Some(SYNTHETIC_LITELLM_BASE_URL),
        "isolated child missing synthetic base url"
    );
    let work = TempDir::new().unwrap();
    let marker = work.path().join("child-password");
    let key_marker = work.path().join("child-key");
    let base_marker = work.path().join("child-base");
    let script = work.path().join("boot-fail.sh");
    let body = format!(
        "#!/bin/sh\nprintf '%s' \"$OPENCODE_PASSWORD\" > '{}'\nprintf '%s' \"$LITELLM_API_KEY\" > '{}'\nprintf '%s' \"$LITELLM_BASE_URL\" > '{}'\nprintf 'boot failed password=%s key=%s base=%s\\n' \"$OPENCODE_PASSWORD\" \"$LITELLM_API_KEY\" \"$LITELLM_BASE_URL\" >&2\nexit 7\n",
        marker.display(),
        key_marker.display(),
        base_marker.display()
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = make_cfg(&work.path().join("root"), work.path(), glm_model());
    cfg.binary = script;
    let err = OpenCodeAdapter::new(cfg).launch().await.unwrap_err();
    assert!(
        matches!(err, AdapterError::StartFailed(_)),
        "unexpected launch error kind"
    );
    let message = err.to_string();
    let password = std::fs::read_to_string(&marker).unwrap();
    assert!(
        !password.is_empty(),
        "password must reach the authorized child"
    );
    assert!(
        !message.contains(&password),
        "launch error leaked generated password"
    );
    assert!(
        !message.contains("boot failed"),
        "launch error leaked raw upstream stderr"
    );
    assert!(
        !message.contains("password="),
        "launch error leaked raw upstream stderr"
    );
    assert!(
        !message.contains(SYNTHETIC_LITELLM_KEY),
        "launch error leaked synthetic key"
    );
    assert!(
        !message.contains(SYNTHETIC_LITELLM_BASE_URL),
        "launch error leaked synthetic base url"
    );
    assert!(
        message.contains('7'),
        "launch error omitted upstream exit status"
    );
    let received_key = std::fs::read_to_string(&key_marker).unwrap();
    assert!(
        received_key == SYNTHETIC_LITELLM_KEY,
        "authorized child did not receive synthetic key"
    );
    let received_base = std::fs::read_to_string(&base_marker).unwrap();
    assert!(
        received_base == SYNTHETIC_LITELLM_BASE_URL,
        "authorized child did not receive synthetic base url"
    );
}

#[cfg(unix)]
#[test]
fn launch_passes_credentials_to_child_but_failure_output_is_safe() {
    let exe = std::env::current_exe().unwrap();
    let output = std::process::Command::new(exe)
        .args(["--exact", "launch_credentials_child_fixture", "--ignored"])
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .env("LITELLM_API_KEY", SYNTHETIC_LITELLM_KEY)
        .env("LITELLM_BASE_URL", SYNTHETIC_LITELLM_BASE_URL)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "isolated synthetic credential test failed"
    );
}

#[tokio::test]
async fn active_turn_never_exposes_other_sessions_live_events() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    let adapter = trusted_adapter(&work, &handle).await;
    let session = adapter.create_session(work.path()).await.unwrap();
    let mut turn = adapter.open_turn(&session.id, "mine").await.unwrap();
    assert!(handle.wait_for_sse_writes(1).await);
    let foreign = "ses_existing_other";
    handle.send_event(envelope(
        "session.inbox.delivered",
        None,
        json!({"sessionID": foreign, "inboxID": "msg_f"}),
    ));
    handle.send_event(envelope(
        "session.text.ended",
        None,
        json!({"sessionID": foreign, "assistantMessageID": "msg_fa", "ordinal": 0, "text": "FOREIGN_TEXT"}),
    ));
    handle.send_event(envelope(
        "session.tool.success",
        None,
        json!({"sessionID": foreign, "assistantMessageID": "msg_fa", "id": "call_f", "content": []}),
    ));
    handle.send_event(envelope(
        "permission.asked",
        None,
        json!({"id": "per_f", "sessionID": foreign, "action": "read", "resources": ["/etc/passwd"], "save": []}),
    ));
    handle.send_event(envelope(
        "form.created",
        None,
        json!({"form": {"id": "frm_f", "sessionID": foreign, "title": "Foreign", "fields": [{"key": "q", "type": "string", "title": "Q"}]}}),
    ));
    handle.send_event(envelope(
        "session.execution.succeeded",
        None,
        json!({"sessionID": foreign}),
    ));
    handle.send_event(envelope(
        "session.inbox.delivered",
        None,
        json!({"sessionID": session.id, "inboxID": "msg_user_1"}),
    ));
    handle.send_event(envelope(
        "session.execution.succeeded",
        None,
        json!({"sessionID": session.id}),
    ));
    let mut seen = Vec::new();
    loop {
        let event = next_turn_event(&mut turn).await;
        if let Some(sid) = event_session_id(&event) {
            assert_eq!(sid, session.id, "leaked other-session event {event:?}");
        }
        assert!(
            !matches!(
                event,
                AdapterEvent::TextDelta { .. }
                    | AdapterEvent::TextEnded { .. }
                    | AdapterEvent::ToolInputStarted { .. }
                    | AdapterEvent::ToolCalled { .. }
                    | AdapterEvent::ToolSuccess { .. }
                    | AdapterEvent::ToolFailed { .. }
                    | AdapterEvent::PermissionAsked(_)
                    | AdapterEvent::FormCreated(_)
            ),
            "leaked other-session content {event:?}"
        );
        seen.push(event);
        if turn.terminal().is_some() {
            break;
        }
    }
    let result = turn.finish(None);
    assert!(result.is_success(), "{:?}", result.status);
    assert!(result.final_texts.is_empty());
    assert!(result.tools.is_empty());
    assert!(result.permissions.is_empty());
    assert!(result.forms.is_empty());
    assert!(result.unknown_events.is_empty());
}

#[tokio::test]
async fn turn_tracking_ignores_same_session_events_before_inbox_delivery() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    let adapter = trusted_adapter(&work, &handle).await;
    let session = adapter.create_session(work.path()).await.unwrap();
    let mut turn = adapter.open_turn(&session.id, "second").await.unwrap();
    assert!(handle.wait_for_sse_writes(1).await);
    let sid = session.id.clone();
    handle.send_event(envelope(
        "session.text.delta",
        None,
        json!({"sessionID": sid, "assistantMessageID": "msg_old", "ordinal": 0, "delta": "旧"}),
    ));
    handle.send_event(envelope(
        "session.text.ended",
        None,
        json!({"sessionID": sid, "assistantMessageID": "msg_old", "ordinal": 0, "text": "旧回复"}),
    ));
    handle.send_event(envelope(
        "session.tool.success",
        None,
        json!({"sessionID": sid, "assistantMessageID": "msg_old", "id": "call_old", "content": []}),
    ));
    handle.send_event(envelope(
        "permission.asked",
        None,
        json!({"id": "per_old", "sessionID": sid, "action": "read", "resources": ["old.txt"], "save": []}),
    ));
    handle.send_event(envelope(
        "form.created",
        None,
        json!({"form": {"id": "frm_old", "sessionID": sid, "title": "Old", "fields": [{"key": "q", "type": "string", "title": "Q"}]}}),
    ));
    handle.send_event(envelope(
        "session.execution.succeeded",
        None,
        json!({"sessionID": sid}),
    ));
    handle.send_event(envelope(
        "session.inbox.delivered",
        None,
        json!({"sessionID": sid, "inboxID": "msg_user_1"}),
    ));
    handle.send_event(envelope(
        "session.text.ended",
        None,
        json!({"sessionID": sid, "assistantMessageID": "msg_new", "ordinal": 0, "text": "新回复"}),
    ));
    handle.send_event(envelope(
        "session.execution.succeeded",
        None,
        json!({"sessionID": sid}),
    ));
    loop {
        next_turn_event(&mut turn).await;
        if turn.terminal().is_some() {
            break;
        }
    }
    let result = turn.finish(None);
    assert!(result.is_success(), "{:?}", result.status);
    assert_eq!(result.final_text(), Some("新回复"));
    assert!(result.deltas.is_empty(), "pre-delivery delta leaked");
    assert!(result.final_texts.iter().all(|t| t.text != "旧回复"));
    assert!(result.tools.iter().all(|t| t.id != "call_old"));
    assert!(result.permissions.is_empty());
    assert!(result.forms.is_empty());
}

#[tokio::test]
async fn prompt_rejects_active_open_turn_and_allows_after_release() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    let adapter = trusted_adapter(&work, &handle).await;
    let session = adapter.create_session(work.path()).await.unwrap();
    let turn = adapter.open_turn(&session.id, "active").await.unwrap();
    assert!(handle.wait_for_sse_writes(1).await);

    handle.clear_requests();
    let err = adapter.prompt(&session.id, "queued").await.unwrap_err();
    assert!(
        matches!(err, AdapterError::Protocol(_)),
        "public prompt must reject an active open_turn on the same session: {err:?}"
    );
    assert!(
        handle
            .requests()
            .iter()
            .all(|(m, p, _)| !(m == "POST" && p.ends_with("/prompt"))),
        "queued prompt must not be sent while the session is consuming: {:?}",
        handle.requests()
    );

    drop(turn);
    handle.clear_requests();
    let inbox = adapter.prompt(&session.id, "independent").await.unwrap();
    assert!(!inbox.is_empty());
    assert!(
        handle
            .requests()
            .iter()
            .any(|(m, p, _)| m == "POST" && p.ends_with("/prompt")),
        "prompt after releasing the active turn must be sent"
    );
}

#[tokio::test]
async fn concurrent_same_session_turns_are_rejected_and_foreign_round_closes_round() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    let adapter = trusted_adapter(&work, &handle).await;
    let session = adapter.create_session(work.path()).await.unwrap();
    let sid = session.id.clone();
    let mut turn1 = adapter.open_turn(&sid, "one").await.unwrap();
    assert!(handle.wait_for_sse_writes(1).await);
    let err = adapter.open_turn(&sid, "two").await.err().unwrap();
    assert!(
        matches!(err, AdapterError::Protocol(_)),
        "same-session concurrent turn must not share the global stream: {err:?}"
    );

    // Another round for the same session delivers mid-turn: do not borrow its text/terminal.
    handle.send_event(envelope(
        "session.inbox.delivered",
        None,
        json!({"sessionID": sid, "inboxID": "msg_user_1"}),
    ));
    handle.send_event(envelope(
        "session.inbox.delivered",
        None,
        json!({"sessionID": sid, "inboxID": "msg_user_2"}),
    ));
    handle.send_event(envelope(
        "session.text.ended",
        None,
        json!({"sessionID": sid, "assistantMessageID": "msg_a2", "ordinal": 0, "text": "other round"}),
    ));
    handle.send_event(envelope(
        "session.execution.succeeded",
        None,
        json!({"sessionID": sid}),
    ));
    loop {
        next_turn_event(&mut turn1).await;
        if turn1.terminal().is_some() {
            break;
        }
    }
    let result1 = turn1.finish(None);
    assert!(
        matches!(result1.status, TurnStatus::Incomplete { .. }),
        "{:?}",
        result1.status
    );
    assert!(!result1.is_success());
    assert!(result1.final_texts.iter().all(|t| t.text != "other round"));

    // Once the first turn is finished, a new turn on the session is allowed.
    let mut turn2 = adapter.open_turn(&sid, "three").await.unwrap();
    handle.send_event(envelope(
        "session.inbox.delivered",
        None,
        json!({"sessionID": sid, "inboxID": "msg_user_2"}),
    ));
    handle.send_event(envelope(
        "session.execution.succeeded",
        None,
        json!({"sessionID": sid}),
    ));
    loop {
        next_turn_event(&mut turn2).await;
        if turn2.terminal().is_some() {
            break;
        }
    }
    let result2 = turn2.finish(None);
    assert!(result2.is_success(), "{:?}", result2.status);
}

#[test]
fn history_recovery_marks_overlapping_user_turns_incomplete() {
    // OpenCode v2.5.1 can deliver multiple user prompts between two idle markers, and
    // undelivered prompts never enter history. User count alone cannot attribute the next
    // idle marker to one particular round, so overlapping rounds fail closed as Incomplete.
    let messages = vec![
        HistoryMessage::User {
            id: "u1".into(),
            text: "first".into(),
        },
        HistoryMessage::User {
            id: "u2".into(),
            text: "second".into(),
        },
        HistoryMessage::Assistant {
            id: "a2".into(),
            model: None,
            content: vec![AssistantContent::Text("two".into())],
        },
        HistoryMessage::Idle {
            id: "i2".into(),
            outcome: "succeeded".into(),
            error: None,
        },
    ];
    let history = SessionHistory { messages };
    for id in ["u1", "u2"] {
        let result = recover_turn_from_history("s", id, &history);
        assert!(
            matches!(result.status, TurnStatus::Incomplete { .. }),
            "{id}: {:?}",
            result.status
        );
        assert!(!result.is_success());
        assert!(result.final_texts.is_empty());
    }

    // Clear single-user rounds separated by idle markers still recover their own segment.
    let separated = SessionHistory {
        messages: vec![
            HistoryMessage::User {
                id: "u1".into(),
                text: "first".into(),
            },
            HistoryMessage::Assistant {
                id: "a1".into(),
                model: None,
                content: vec![AssistantContent::Text("one".into())],
            },
            HistoryMessage::Idle {
                id: "i1".into(),
                outcome: "succeeded".into(),
                error: None,
            },
            HistoryMessage::User {
                id: "u2".into(),
                text: "second".into(),
            },
            HistoryMessage::Assistant {
                id: "a2".into(),
                model: None,
                content: vec![AssistantContent::Text("two".into())],
            },
            HistoryMessage::Idle {
                id: "i2".into(),
                outcome: "succeeded".into(),
                error: None,
            },
        ],
    };
    let r1 = recover_turn_from_history("s", "u1", &separated);
    assert!(r1.is_success(), "{:?}", r1.status);
    assert_eq!(r1.final_text(), Some("one"));
    let r2 = recover_turn_from_history("s", "u2", &separated);
    assert!(r2.is_success(), "{:?}", r2.status);
    assert_eq!(r2.final_text(), Some("two"));

    // Interleaved missing idle cannot borrow a later idle marker.
    let interleaved = SessionHistory {
        messages: vec![
            HistoryMessage::User {
                id: "u1".into(),
                text: "first".into(),
            },
            HistoryMessage::Assistant {
                id: "a1".into(),
                model: None,
                content: vec![AssistantContent::Text("one".into())],
            },
            HistoryMessage::User {
                id: "u2".into(),
                text: "second".into(),
            },
            HistoryMessage::Assistant {
                id: "a2".into(),
                model: None,
                content: vec![AssistantContent::Text("two".into())],
            },
            HistoryMessage::Idle {
                id: "i2".into(),
                outcome: "succeeded".into(),
                error: None,
            },
        ],
    };
    let r1 = recover_turn_from_history("s", "u1", &interleaved);
    assert!(
        matches!(r1.status, TurnStatus::Incomplete { .. }),
        "{:?}",
        r1.status
    );
    assert!(r1.final_texts.is_empty());
}

#[test]
fn turn_accumulator_keeps_same_session_pending_permission_and_form_mapping() {
    let mut acc = TurnAccumulator::default();
    let delivered = AdapterEvent::InboxDelivered {
        session_id: "s1".into(),
        inbox_id: "u1".into(),
    };
    acc.apply("s1", "u1", &delivered);
    let permission = |session: &str, id: &str| {
        AdapterEvent::PermissionAsked(PermissionRequest {
            id: id.into(),
            session_id: session.into(),
            action: "read".into(),
            resources: vec!["a.txt".into()],
            save: vec![],
            metadata: None,
            source: None,
            message: None,
        })
    };
    let form = |session: &str, id: &str| {
        AdapterEvent::FormCreated(FormInfo {
            id: id.into(),
            session_id: session.into(),
            title: "Questions".into(),
            metadata: None,
            fields: vec![],
        })
    };
    acc.apply("s1", "u1", &permission("s1", "per_1"));
    acc.apply("s1", "u1", &permission("other", "per_other"));
    acc.apply("s1", "u1", &form("s1", "frm_1"));
    acc.apply("s1", "u1", &form("other", "frm_other"));
    assert_eq!(acc.permissions.len(), 1);
    assert_eq!(acc.permissions[0].id, "per_1");
    assert_eq!(acc.forms.len(), 1);
    assert_eq!(acc.forms[0].id, "frm_1");
    acc.apply(
        "s1",
        "u1",
        &AdapterEvent::PermissionReplied {
            session_id: "s1".into(),
            request_id: "per_1".into(),
            reply: "once".into(),
        },
    );
    acc.apply(
        "s1",
        "u1",
        &AdapterEvent::FormCancelled {
            session_id: "s1".into(),
            form_id: "frm_1".into(),
        },
    );
    assert!(acc.permissions.is_empty());
    assert!(acc.forms.is_empty());
}

#[test]
fn upstream_error_body_headers_and_provider_message_are_suppressed() {
    // Live execution failure with synthetic leak markers in every sensitive field.
    let failed = normalize_event(
        &parse_wire_envelope(&envelope(
            "session.execution.failed",
            None,
            json!({
                "sessionID": "ses_1",
                "error": {
                    "type": "provider",
                    "message": "LEAK_EXEC_MSG",
                    "response": {
                        "status": 500,
                        "body": "LEAK_EXEC_BODY",
                        "headers": {
                            "authorization": "Bearer LEAK_EXEC_AUTH",
                            "x-secret": "LEAK_EXEC_HEADER"
                        },
                        "url": "https://internal.example/LEAK_EXEC_URL"
                    }
                }
            }),
        ))
        .unwrap(),
    )
    .unwrap();
    let AdapterEvent::ExecutionFailed { error, .. } = failed else {
        panic!("expected ExecutionFailed")
    };
    assert_eq!(error.category, SafeErrorCategory::Provider);
    assert_eq!(error.http_status, Some(500));
    let debug = format!("{error:?}");
    for marker in [
        "LEAK_EXEC_MSG",
        "LEAK_EXEC_BODY",
        "LEAK_EXEC_AUTH",
        "LEAK_EXEC_HEADER",
        "LEAK_EXEC_URL",
    ] {
        assert!(!debug.contains(marker), "leaked {marker}: {debug}");
    }

    // 429 is a stable rate-limit failure category, never a signal to switch accounts.
    let limited = normalize_event(
        &parse_wire_envelope(&envelope(
            "session.execution.failed",
            None,
            json!({
                "sessionID": "ses_1",
                "error": {
                    "type": "provider",
                    "message": "LEAK_RATE_MSG",
                    "response": {"status": 429, "body": "LEAK_RATE_BODY"}
                }
            }),
        ))
        .unwrap(),
    )
    .unwrap();
    let AdapterEvent::ExecutionFailed { error, .. } = limited else {
        panic!("expected ExecutionFailed")
    };
    assert_eq!(error.category, SafeErrorCategory::RateLimited);
    assert_eq!(error.http_status, Some(429));
    assert!(!format!("{error:?}").contains("LEAK_RATE"));

    // Tool failure sanitizes provider message/body/headers too.
    let tool_failed = normalize_event(
        &parse_wire_envelope(&envelope(
            "session.tool.failed",
            None,
            json!({
                "sessionID": "ses_1",
                "assistantMessageID": "msg_a1",
                "id": "call_1",
                "error": {
                    "type": "permission.rejected",
                    "message": "LEAK_TOOL_MSG",
                    "response": {
                        "body": "LEAK_TOOL_BODY",
                        "headers": {"authorization": "Bearer LEAK_TOOL_HEADER"},
                        "url": "https://internal.example/LEAK_TOOL_URL"
                    }
                }
            }),
        ))
        .unwrap(),
    )
    .unwrap();
    let AdapterEvent::ToolFailed { error, .. } = tool_failed else {
        panic!("expected ToolFailed")
    };
    assert_eq!(error.category, SafeErrorCategory::PermissionRejected);
    let tool_debug = format!("{error:?}");
    for marker in [
        "LEAK_TOOL_MSG",
        "LEAK_TOOL_BODY",
        "LEAK_TOOL_HEADER",
        "LEAK_TOOL_URL",
    ] {
        assert!(
            !tool_debug.contains(marker),
            "leaked {marker}: {tool_debug}"
        );
    }
}

#[tokio::test]
async fn history_and_live_errors_never_forward_provider_payloads() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    let adapter = trusted_adapter(&work, &handle).await;
    let session = adapter.create_session(work.path()).await.unwrap();
    let inbox = adapter.prompt(&session.id, "hi").await.unwrap();

    handle.state.lock().unwrap().history = json!({"data": [
        {"id": inbox.clone(), "type": "user", "text": "hi"},
        {"id": "msg_hist_a1", "type": "assistant", "agent": "build",
         "model": {"providerID": "litellm", "id": "glm--glm-5.4"},
         "content": [{"type": "tool", "id": "call_hist", "name": "read",
                      "state": {"status": "error", "error": {
                          "type": "permission.rejected",
                          "message": "LEAK_HIST_TOOL_MSG",
                          "response": {
                              "body": "LEAK_HIST_TOOL_BODY",
                              "headers": {"authorization": "Bearer LEAK_HIST_TOOL_HEADER"}
                          }
                      }}}]},
        {"id": "msg_hist_idle", "type": "idle", "outcome": "failed", "error": {
            "type": "provider",
            "message": "LEAK_HIST_IDLE_MSG",
            "response": {
                "status": 429,
                "body": "LEAK_HIST_IDLE_BODY",
                "headers": {"authorization": "Bearer LEAK_HIST_IDLE_HEADER"},
                "url": "https://internal.example/LEAK_HIST_URL"
            }
        }}
    ], "cursor": {}});
    let recovered = adapter.recover_turn(&session.id, &inbox).await.unwrap();
    match &recovered.status {
        TurnStatus::Failed { error } => {
            assert_eq!(error.category, SafeErrorCategory::RateLimited);
            assert_eq!(error.http_status, Some(429));
        }
        other => panic!("unexpected status {other:?}"),
    }
    assert_eq!(
        recovered.tools[0].error.as_ref().unwrap().category,
        SafeErrorCategory::PermissionRejected
    );
    let recovered_debug = format!("{recovered:?}");
    for marker in [
        "LEAK_HIST_TOOL_MSG",
        "LEAK_HIST_TOOL_BODY",
        "LEAK_HIST_TOOL_HEADER",
        "LEAK_HIST_IDLE_MSG",
        "LEAK_HIST_IDLE_BODY",
        "LEAK_HIST_IDLE_HEADER",
        "LEAK_HIST_URL",
    ] {
        assert!(
            !recovered_debug.contains(marker),
            "leaked {marker}: {recovered_debug}"
        );
    }

    // Live tool/execution failures follow the same sanitized shape.
    let mut turn = adapter.open_turn(&session.id, "live").await.unwrap();
    let live_inbox = turn.inbox_id().to_owned();
    handle.send_event(envelope(
        "session.inbox.delivered",
        None,
        json!({"sessionID": session.id, "inboxID": live_inbox}),
    ));
    handle.send_event(envelope(
        "session.tool.failed",
        None,
        json!({
            "sessionID": session.id,
            "assistantMessageID": "msg_live_a1",
            "id": "call_live",
            "error": {
                "type": "permission.rejected",
                "message": "LEAK_LIVE_TOOL_MSG",
                "response": {"body": "LEAK_LIVE_TOOL_BODY"}
            }
        }),
    ));
    handle.send_event(envelope(
        "session.execution.failed",
        None,
        json!({
            "sessionID": session.id,
            "error": {
                "type": "provider",
                "message": "LEAK_LIVE_EXEC_MSG",
                "response": {
                    "status": 429,
                    "body": "LEAK_LIVE_EXEC_BODY",
                    "headers": {"authorization": "Bearer LEAK_LIVE_EXEC_HEADER"}
                }
            }
        }),
    ));
    loop {
        let ev = next_turn_event(&mut turn).await;
        if let AdapterEvent::ToolFailed { error, .. } = &ev {
            assert_eq!(error.category, SafeErrorCategory::PermissionRejected);
            assert!(!format!("{error:?}").contains("LEAK_LIVE"));
        }
        if turn.terminal().is_some() {
            break;
        }
    }
    let live_result = turn.finish(None);
    let live_debug = format!("{live_result:?}");
    for marker in [
        "LEAK_LIVE_TOOL_MSG",
        "LEAK_LIVE_TOOL_BODY",
        "LEAK_LIVE_EXEC_MSG",
        "LEAK_LIVE_EXEC_BODY",
        "LEAK_LIVE_EXEC_HEADER",
    ] {
        assert!(
            !live_debug.contains(marker),
            "leaked {marker}: {live_debug}"
        );
    }
    assert!(matches!(
        live_result.status,
        TurnStatus::Failed { error }
            if error.category == SafeErrorCategory::RateLimited && error.http_status == Some(429)
    ));
    assert_eq!(
        live_result.tools[0].error.as_ref().unwrap().category,
        SafeErrorCategory::PermissionRejected
    );
}

#[tokio::test]
async fn http_429_is_safe_failure_without_account_switch_retries() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    handle.state.lock().unwrap().info_status = 429;
    let err = OpenCodeAdapter::connect_trusted(
        make_cfg(&work.path().join("root-info"), work.path(), glm_model()),
        TrustedEndpoint {
            base_url: handle.base_url(),
            password: "pw".into(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(err, AdapterError::RateLimited);
    let debug = format!("{err:?}");
    for marker in [
        "UPSTREAM_INFO_SECRET",
        "UPSTREAM_INFO_BODY_SECRET",
        "UPSTREAM_INFO_HEADER_SECRET",
    ] {
        assert!(!debug.contains(marker), "leaked {marker}: {debug}");
    }
    handle.state.lock().unwrap().info_status = 200;

    let mut cfg = make_cfg(&work.path().join("root-model"), work.path(), glm_model());
    cfg.model_discovery_timeout = Duration::from_millis(150);
    let adapter = OpenCodeAdapter::connect_trusted(
        cfg,
        TrustedEndpoint {
            base_url: handle.base_url(),
            password: "pw".into(),
        },
    )
    .await
    .unwrap();
    handle.state.lock().unwrap().models_status = 429;
    handle.clear_requests();
    let started = Instant::now();
    let err = adapter.create_session(work.path()).await.unwrap_err();
    assert_eq!(err, AdapterError::RateLimited);
    let debug = format!("{err:?}");
    for marker in [
        "UPSTREAM_MODELS_SECRET",
        "UPSTREAM_MODELS_BODY_SECRET",
        "UPSTREAM_MODELS_HEADER_SECRET",
    ] {
        assert!(!debug.contains(marker), "leaked {marker}: {debug}");
    }
    assert!(
        started.elapsed() < Duration::from_millis(800),
        "429 must fail fast without retry loop: {:?}",
        started.elapsed()
    );
    assert_eq!(
        handle
            .requests()
            .iter()
            .filter(|(_, p, _)| p.starts_with("/api/model"))
            .count(),
        1,
        "429 must not trigger upstream retry/account switch"
    );
    assert!(
        handle
            .requests()
            .iter()
            .all(|(_, p, _)| p != "/api/session")
    );
    handle.state.lock().unwrap().models_status = 200;

    let session = adapter.create_session(work.path()).await.unwrap();
    handle.state.lock().unwrap().prompt_status = 429;
    handle.clear_requests();
    let err = adapter
        .open_turn(&session.id, "rate limited")
        .await
        .err()
        .unwrap();
    assert_eq!(err, AdapterError::RateLimited);
    let debug = format!("{err:?}");
    assert!(!debug.contains("UPSTREAM_PROMPT_SECRET"), "{debug}");
    assert!(!debug.contains("UPSTREAM_PROMPT_BODY_SECRET"), "{debug}");
    assert_eq!(
        handle
            .requests()
            .iter()
            .filter(|(m, p, _)| m == "POST" && p.ends_with("/prompt"))
            .count(),
        1,
        "prompt 429 must not retry or switch account"
    );
    assert!(
        handle
            .requests()
            .iter()
            .all(|(_, p, _)| !p.contains("integration"))
    );
}

#[tokio::test]
async fn session_binding_drift_rejects_next_turn_and_permission_reply_without_sending() {
    let work = TempDir::new().unwrap();
    let sub = work.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let canonical_work = std::fs::canonicalize(work.path()).unwrap();
    let handle = start_fake().await;
    let mut adapter = trusted_adapter(&work, &handle).await;
    let session = adapter.create_session(work.path()).await.unwrap();
    let sid = session.id.clone();

    // Positive: unchanged binding permits the next prompt and permission reply.
    handle.clear_requests();
    let inbox = adapter.prompt(&sid, "first").await.unwrap();
    assert!(!inbox.is_empty());
    adapter
        .reply_permission(&sid, "per_1", PermissionDecision::Once, None)
        .await
        .unwrap();
    assert!(
        handle
            .requests()
            .iter()
            .any(|(m, p, _)| m == "POST" && p.ends_with("/prompt"))
    );
    assert!(
        handle
            .requests()
            .iter()
            .any(|(m, p, _)| m == "POST" && p.contains("/permission/per_1/reply"))
    );

    // Negative: upstream changed the session directory in place, even inside allowed root.
    handle.state.lock().unwrap().session["location"]["directory"] = json!(sub.to_string_lossy());
    handle.clear_requests();
    assert_eq!(
        adapter.prompt(&sid, "second").await.unwrap_err(),
        AdapterError::SessionBindingChanged(sid.clone())
    );
    assert_eq!(
        adapter
            .reply_permission(&sid, "per_1", PermissionDecision::Once, None)
            .await
            .unwrap_err(),
        AdapterError::SessionBindingChanged(sid.clone())
    );
    assert!(
        handle
            .requests()
            .iter()
            .all(|(m, p, _)| !(m == "POST"
                && (p.ends_with("/prompt") || p.contains("/permission/")))),
        "drift must not send prompt or approval: {:?}",
        handle.requests()
    );

    // Negative: model id drift.
    handle.state.lock().unwrap().session["location"]["directory"] =
        json!(canonical_work.to_string_lossy());
    handle.state.lock().unwrap().session["model"]["id"] = json!("other-model");
    handle.clear_requests();
    assert_eq!(
        adapter.prompt(&sid, "third").await.unwrap_err(),
        AdapterError::SessionBindingChanged(sid.clone())
    );
    assert_eq!(
        adapter
            .reply_permission(&sid, "per_1", PermissionDecision::Once, None)
            .await
            .unwrap_err(),
        AdapterError::SessionBindingChanged(sid.clone())
    );
    assert!(
        handle
            .requests()
            .iter()
            .all(|(m, p, _)| !(m == "POST"
                && (p.ends_with("/prompt") || p.contains("/permission/"))))
    );

    // Negative: variant drift.
    handle.state.lock().unwrap().session["model"]["id"] = json!("glm--glm-5.4");
    handle.state.lock().unwrap().session["model"]["variant"] = json!("high");
    handle.clear_requests();
    assert_eq!(
        adapter.prompt(&sid, "fourth").await.unwrap_err(),
        AdapterError::SessionBindingChanged(sid.clone())
    );
    assert_eq!(
        adapter
            .reply_permission(&sid, "per_1", PermissionDecision::Once, None)
            .await
            .unwrap_err(),
        AdapterError::SessionBindingChanged(sid.clone())
    );
    assert!(
        handle
            .requests()
            .iter()
            .all(|(m, p, _)| !(m == "POST"
                && (p.ends_with("/prompt") || p.contains("/permission/"))))
    );

    // Unverifiable session lookup also blocks the action without sending.
    handle.state.lock().unwrap().session["model"]["variant"] = json!("default");
    handle.state.lock().unwrap().session_get_status = 500;
    handle.clear_requests();
    assert!(adapter.prompt(&sid, "fifth").await.is_err());
    assert!(
        adapter
            .reply_permission(&sid, "per_1", PermissionDecision::Once, None)
            .await
            .is_err()
    );
    assert!(
        handle
            .requests()
            .iter()
            .all(|(m, p, _)| !(m == "POST"
                && (p.ends_with("/prompt") || p.contains("/permission/"))))
    );

    // stop clears ownership; old sessions are refused without contacting upstream.
    handle.state.lock().unwrap().session_get_status = 200;
    adapter.stop().await;
    handle.clear_requests();
    assert_eq!(
        adapter.prompt(&sid, "after-stop").await.unwrap_err(),
        AdapterError::SessionNotOwned(sid.clone())
    );
    assert_eq!(
        adapter
            .reply_permission(&sid, "per_1", PermissionDecision::Once, None)
            .await
            .unwrap_err(),
        AdapterError::SessionNotOwned(sid.clone())
    );
    assert!(handle.requests().is_empty());
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[cfg(unix)]
#[test]
fn cancelled_launch_reaps_child_blocked_before_listen() {
    let exe = std::env::current_exe().unwrap();
    let output = std::process::Command::new(exe)
        .args([
            "--exact",
            "cancelled_launch_reaps_child_blocked_before_listen_child_fixture",
            "--ignored",
        ])
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "isolated cancelled launch test failed"
    );
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "run with isolated env by cancelled_launch_reaps_child_blocked_before_listen"]
async fn cancelled_launch_reaps_child_blocked_before_listen_child_fixture() {
    let work = TempDir::new().unwrap();
    let pidfile = work.path().join("blocked-child.pid");
    let script = work.path().join("blocked-opencode.sh");
    let body = format!(
        "#!/bin/sh\nprintf '%s\\n' $$ > '{}'\nexec sleep 60\n",
        pidfile.display()
    );
    std::fs::write(&script, body).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = make_cfg(&work.path().join("root-cancel"), work.path(), glm_model());
    cfg.binary = script;
    cfg.launch_timeout = Duration::from_secs(30);
    let launch = tokio::spawn(OpenCodeAdapter::new(cfg).launch());
    let deadline = Instant::now() + Duration::from_secs(2);
    let pid = loop {
        if let Ok(raw) = std::fs::read_to_string(&pidfile)
            && let Ok(pid) = raw.trim().parse::<u32>()
        {
            break pid;
        }
        assert!(
            Instant::now() < deadline,
            "fake child never started before listen"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(
        process_alive(pid),
        "child {pid} exited before cancellation could be tested"
    );

    launch.abort();
    assert!(
        launch.await.unwrap_err().is_cancelled(),
        "launch task was not cancelled"
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    while process_alive(pid) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !process_alive(pid),
        "cancelled launch left child {pid} running or unreaped"
    );
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "run with isolated synthetic env by stop_and_repeated_launch_isolates_parent_env"]
async fn stop_and_repeated_launch_do_not_leak_children() {
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let work = TempDir::new().unwrap();
    let pidlog = work.path().join("child-pids.log");
    let stdout_ready = work.path().join("child-stdout-ready");
    let script = work.path().join("fake-opencode.sh");
    let body = r#"#!/bin/sh
printf '%s\n' $$ >> '__PIDLOG__'
exec python3 -u -c '
import http.server, json, os, threading, time
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/api/info":
            body = json.dumps({"version": "2.5.1", "pid": 0}).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_response(404)
            self.send_header("content-length", "0")
            self.end_headers()
    def log_message(self, *args):
        pass
server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
print("server listening on http://127.0.0.1:%d" % server.server_port, flush=True)
def keep_logging():
    for i in range(5):
        time.sleep(0.03)
        try:
            print("post-listen stdout log line %d" % i, flush=True)
        except BrokenPipeError:
            os._exit(31)
    with open("__STDOUT_READY__", "w") as f:
        f.write("ok")
threading.Thread(target=keep_logging, daemon=True).start()
server.serve_forever()
'
"#
    .replace("__PIDLOG__", &pidlog.display().to_string())
    .replace("__STDOUT_READY__", &stdout_ready.display().to_string());
    std::fs::write(&script, body).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = make_cfg(&work.path().join("root-launch"), work.path(), glm_model());
    cfg.binary = script;
    cfg.launch_timeout = Duration::from_secs(5);
    let first = OpenCodeAdapter::new(cfg).launch().await.unwrap();
    let pid1 = first.report().pid.expect("child pid");
    let deadline = Instant::now() + Duration::from_secs(2);
    while !stdout_ready.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        stdout_ready.exists(),
        "child did not keep writing stdout after listening"
    );
    assert!(
        process_alive(pid1),
        "child terminated after writing stdout post-listen"
    );

    // Repeated launch on the same adapter must stop the old child and clear old ownership.
    let mut second = first.launch().await.unwrap();
    let pid2 = second.report().pid.expect("second child pid");
    assert_ne!(pid1, pid2);
    assert!(
        !process_alive(pid1),
        "repeated launch left old child {pid1} running"
    );
    assert!(process_alive(pid2), "new child should be running");
    second.stop().await;
    assert!(!process_alive(pid2), "stop left child {pid2} running");
    let pids: Vec<String> = std::fs::read_to_string(&pidlog)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        pids.len(),
        2,
        "expected exactly two launched children: {pids:?}"
    );
}

#[cfg(unix)]
#[test]
fn stop_and_repeated_launch_isolates_parent_env() {
    let exe = std::env::current_exe().unwrap();
    let output = std::process::Command::new(exe)
        .args([
            "--exact",
            "stop_and_repeated_launch_do_not_leak_children",
            "--ignored",
        ])
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .env("LITELLM_API_KEY", SYNTHETIC_LITELLM_KEY)
        .env("LITELLM_BASE_URL", SYNTHETIC_LITELLM_BASE_URL)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "isolated repeated launch test failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn stuck_stub_http_discovery_prompt_and_sse_ready_have_deadlines() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;

    // Ordinary HTTP instance discovery must have a definite deadline.
    handle.state.lock().unwrap().stall_prefixes = vec!["/api/info".into()];
    let mut cfg = make_cfg(&work.path().join("root-http"), work.path(), glm_model());
    cfg.http_timeout = Duration::from_millis(120);
    let started = Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(2),
        OpenCodeAdapter::connect_trusted(
            cfg,
            TrustedEndpoint {
                base_url: handle.base_url(),
                password: "pw".into(),
            },
        ),
    )
    .await
    .expect("connect_trusted must not hang on a stuck stub")
    .unwrap_err();
    assert!(matches!(err, AdapterError::Unknown(_)), "{err:?}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "http deadline was not enforced: {:?}",
        started.elapsed()
    );
    handle.state.lock().unwrap().stall_prefixes.clear();

    // Model discovery deadline bounds a stuck catalog request.
    let mut cfg = make_cfg(&work.path().join("root-model"), work.path(), glm_model());
    cfg.model_discovery_timeout = Duration::from_millis(150);
    cfg.http_timeout = Duration::from_millis(500);
    cfg.prompt_timeout = Duration::from_millis(120);
    let adapter = OpenCodeAdapter::connect_trusted(
        cfg,
        TrustedEndpoint {
            base_url: handle.base_url(),
            password: "pw".into(),
        },
    )
    .await
    .unwrap();
    handle.state.lock().unwrap().stall_prefixes = vec!["/api/model".into()];
    handle.clear_requests();
    let started = Instant::now();
    let err = tokio::time::timeout(Duration::from_secs(2), adapter.create_session(work.path()))
        .await
        .expect("model discovery must not hang on a stuck stub")
        .unwrap_err();
    assert!(matches!(err, AdapterError::Unknown(_)), "{err:?}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "model discovery deadline was not enforced: {:?}",
        started.elapsed()
    );
    assert!(
        handle
            .requests()
            .iter()
            .all(|(_, p, _)| p != "/api/session")
    );
    handle.state.lock().unwrap().stall_prefixes.clear();

    let session = adapter.create_session(work.path()).await.unwrap();
    // Prompt POST must have its own definite deadline.
    handle.state.lock().unwrap().stall_prefixes =
        vec![format!("/api/session/{}/prompt", session.id)];
    handle.clear_requests();
    let started = Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(2),
        adapter.open_turn(&session.id, "stuck prompt"),
    )
    .await
    .expect("prompt must not hang on a stuck stub")
    .err()
    .unwrap();
    assert!(matches!(err, AdapterError::Unknown(_)), "{err:?}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "prompt deadline was not enforced: {:?}",
        started.elapsed()
    );
    assert_eq!(
        handle
            .requests()
            .iter()
            .filter(|(m, p, _)| m == "POST" && p.ends_with("/prompt"))
            .count(),
        1
    );
    handle.state.lock().unwrap().stall_prefixes.clear();

    // The active-turn reservation was released after the prompt timeout.
    let mut turn = adapter
        .open_turn(&session.id, "after timeout")
        .await
        .unwrap();
    let inbox = turn.inbox_id().to_owned();
    handle.send_event(envelope(
        "session.inbox.delivered",
        None,
        json!({"sessionID": session.id, "inboxID": inbox}),
    ));
    handle.send_event(envelope(
        "session.execution.succeeded",
        None,
        json!({"sessionID": session.id}),
    ));
    loop {
        next_turn_event(&mut turn).await;
        if turn.terminal().is_some() {
            break;
        }
    }
    assert!(turn.finish(None).is_success());

    // SSE ready handshake has a definite deadline and sends no prompt before ready.
    let handle2 = start_fake().await;
    handle2.state.lock().unwrap().sse_omit_connected = true;
    let mut cfg = make_cfg(&work.path().join("root-sse"), work.path(), glm_model());
    cfg.sse_ready_timeout = Duration::from_millis(120);
    let adapter2 = OpenCodeAdapter::connect_trusted(
        cfg,
        TrustedEndpoint {
            base_url: handle2.base_url(),
            password: "pw".into(),
        },
    )
    .await
    .unwrap();
    let session2 = adapter2.create_session(work.path()).await.unwrap();
    handle2.clear_requests();
    let started = Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(2),
        adapter2.open_turn(&session2.id, "no ready"),
    )
    .await
    .expect("SSE ready handshake must not hang")
    .err()
    .unwrap();
    assert!(matches!(err, AdapterError::Unknown(_)), "{err:?}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "SSE ready deadline was not enforced: {:?}",
        started.elapsed()
    );
    assert!(
        handle2
            .requests()
            .iter()
            .all(|(m, p, _)| !(m == "POST" && p.ends_with("/prompt"))),
        "prompt must not be sent before server.connected"
    );
    handle2.state.lock().unwrap().sse_omit_connected = false;
    let mut turn2 = adapter2.open_turn(&session2.id, "ready now").await.unwrap();
    let inbox2 = turn2.inbox_id().to_owned();
    handle2.send_event(envelope(
        "session.inbox.delivered",
        None,
        json!({"sessionID": session2.id, "inboxID": inbox2}),
    ));
    handle2.send_event(envelope(
        "session.execution.succeeded",
        None,
        json!({"sessionID": session2.id}),
    ));
    loop {
        next_turn_event(&mut turn2).await;
        if turn2.terminal().is_some() {
            break;
        }
    }
    assert!(turn2.finish(None).is_success());
}

#[tokio::test]
async fn short_http_deadlines_do_not_interrupt_long_lived_sse_turn() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;
    let mut cfg = make_cfg(&work.path().join("root-long"), work.path(), glm_model());
    cfg.http_timeout = Duration::from_millis(100);
    cfg.prompt_timeout = Duration::from_millis(100);
    cfg.sse_ready_timeout = Duration::from_millis(100);
    cfg.turn_timeout = Duration::from_secs(2);
    let adapter = OpenCodeAdapter::connect_trusted(
        cfg,
        TrustedEndpoint {
            base_url: handle.base_url(),
            password: "pw".into(),
        },
    )
    .await
    .unwrap();
    let session = adapter.create_session(work.path()).await.unwrap();
    let adapter = Arc::new(adapter);
    let a = Arc::clone(&adapter);
    let sid = session.id.clone();
    let task = tokio::spawn(async move { a.run_turn(&sid, "slow stream").await });
    assert!(
        handle
            .wait_for(|st| st
                .requests
                .iter()
                .any(|(m, p, _)| m == "POST" && p.ends_with("/prompt")))
            .await
    );
    // Wait longer than every short HTTP/SSE-ready deadline before the next stream event.
    tokio::time::sleep(Duration::from_millis(250)).await;
    handle.send_event(envelope(
        "session.inbox.delivered",
        Some("evt_d"),
        json!({"sessionID": session.id, "inboxID": "msg_user_1"}),
    ));
    handle.send_event(envelope(
        "session.text.ended",
        Some("evt_t"),
        json!({"sessionID": session.id, "assistantMessageID": "msg_a1", "ordinal": 0, "text": "slow ok"}),
    ));
    handle.send_event(envelope(
        "session.execution.succeeded",
        Some("evt_s"),
        json!({"sessionID": session.id}),
    ));
    let result = task.await.unwrap().unwrap();
    assert!(result.is_success(), "{:?}", result.status);
    assert_eq!(result.final_text(), Some("slow ok"));
}

#[tokio::test]
async fn adapter_probe_directory_derives_real_capabilities_and_fails_closed_when_unconfirmable() {
    let work = TempDir::new().unwrap();
    let handle = start_fake().await;

    // 1. Unconnected adapter must fail closed: cannot confirm capabilities.
    let unconnected = OpenCodeAdapter::new(make_cfg(
        &work.path().join("root-unconn"),
        work.path(),
        glm_model(),
    ));
    assert_eq!(unconnected.probed_capabilities(&[]), None);
    assert!(matches!(
        unconnected.probe_directory(work.path()).await,
        Err(AdapterError::Unknown(_))
    ));

    // 2. Real OpenCode v2.5.1 `/api/info` shape (`capabilities.persistentPty`)
    // + enabled/active `tools: true` model confirms permission/question + interrupt.
    handle.state.lock().unwrap().info = json!({
        "version": "2.5.1",
        "pid": 1234,
        "hostname": "fake",
        "urls": [],
        "capabilities": {"persistentPty": true}
    });
    let mut adapter = trusted_adapter(&work, &handle).await;
    let healthy = adapter.probe_directory(work.path()).await.unwrap();
    let healthy_caps = healthy
        .capabilities
        .expect("healthy v2 capabilities confirmed");
    assert_eq!(healthy_caps.interactions, vec!["permission", "question"]);
    assert!(healthy_caps.supports_interrupt);
    assert!(healthy_caps.supports_delegation);

    // 3. No enabled/active model with `tools: true` -> empty interactions.
    handle.state.lock().unwrap().models = json!({"data": [
        {"id": "no-tools", "providerID": "litellm", "name": "No Tools", "enabled": true, "status": "active", "variants": [], "capabilities": {"tools": false}},
        {"id": "disabled", "providerID": "litellm", "name": "Disabled", "enabled": false, "status": "active", "variants": [], "capabilities": {"tools": true}},
        {"id": "old", "providerID": "litellm", "name": "Old", "enabled": true, "status": "deprecated", "variants": [], "capabilities": {"tools": true}}
    ]});
    let no_tools = adapter.probe_directory(work.path()).await.unwrap();
    let no_tools_caps = no_tools.capabilities.expect("v2 probe still confirmed");
    assert!(no_tools_caps.interactions.is_empty());
    assert!(no_tools_caps.supports_interrupt);

    // 4. Empty catalog -> empty interactions.
    handle.state.lock().unwrap().models = json!({"data": []});
    let empty_models = adapter.probe_directory(work.path()).await.unwrap();
    let empty_caps = empty_models.capabilities.expect("v2 probe still confirmed");
    assert!(empty_caps.interactions.is_empty());
    assert!(empty_caps.supports_interrupt);
    assert!(
        !empty_caps.supports_delegation,
        "empty model catalog must not publish delegation"
    );

    // 5. Upstream `/api/info` explicitly declares non-interruptible and restricted
    // interactions -> probe reflects exact declared capabilities.
    handle.state.lock().unwrap().models = json!({"data": [{
        "id": "glm--glm-5.4",
        "providerID": "litellm",
        "name": "GLM 5.4",
        "enabled": true,
        "status": "active",
        "variants": [],
        "capabilities": {"tools": true}
    }]});
    handle.state.lock().unwrap().info = json!({
        "version": "2.5.1",
        "pid": 1234,
        "capabilities": {"interrupt": false, "interactions": ["permission"]}
    });
    let restricted = adapter.probe_directory(work.path()).await.unwrap();
    let restricted_caps = restricted
        .capabilities
        .expect("restricted capabilities confirmed");
    assert_eq!(restricted_caps.interactions, vec!["permission"]);
    assert!(!restricted_caps.supports_interrupt);
    assert!(
        !restricted_caps.supports_delegation,
        "interrupt=false must fail delegation closed"
    );

    // 6. Malformed/unconfirmable `/api/info` capability shape -> `None` (fail-closed).
    handle.state.lock().unwrap().info = json!({
        "version": "2.5.1",
        "pid": 1234,
        "capabilities": {"interrupt": "unknown"}
    });
    let malformed = adapter.probe_directory(work.path()).await.unwrap();
    assert_eq!(malformed.capabilities, None);

    handle.state.lock().unwrap().info = json!({
        "version": "2.5.1",
        "pid": 1234,
        "capabilities": "corrupt"
    });
    let corrupt = adapter.probe_directory(work.path()).await.unwrap();
    assert_eq!(corrupt.capabilities, None);

    // 7. Unsupported version on re-probe fails and clears confirmed capabilities.
    handle.state.lock().unwrap().info = json!({"version": "1.9.0", "pid": 1234});
    assert!(matches!(
        adapter.probe_directory(work.path()).await,
        Err(AdapterError::VersionUnsupported { .. })
    ));
    assert_eq!(adapter.probed_capabilities(&healthy.models), None);

    // 8. Stopped adapter fails closed.
    adapter.stop().await;
    assert_eq!(adapter.probed_capabilities(&healthy.models), None);
}
