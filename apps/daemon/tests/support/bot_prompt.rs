use std::{fs, os::unix::fs::PermissionsExt, path::Path, sync::Arc, time::Duration};

use clowder_daemon::{
    chat::ChatService,
    targets::{InstanceDef, current_system_account},
};
use clowder_protocol::{CHAT_SUBMIT_TYPE, ChatSubmit};
use serde_json::Value;
use tokio::sync::mpsc;

pub async fn exercise(def: InstanceDef, project: &Path, model: &str, variant: &str) {
    let state = project.parent().unwrap().join("chat-state");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let account = current_system_account().unwrap();
    let mut submit = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: Some("责".repeat(1366)),
        message_type: CHAT_SUBMIT_TYPE.into(),
        request_id: "req_bot_prompt_too_long".into(),
        session_id: "clw_ses_bot".into(),
        environment_id: "env_bot".into(),
        instance_id: def.id.clone(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: Some(account.clone()),
        allow_create_session: true,
        provider_id: def.tool.clone(),
        model_id: model.into(),
        variant: variant.into(),
        text: "first".into(),
        references: Vec::new(),
    };
    let chat = Arc::new(ChatService::new("env_bot", account, vec![def], &state).unwrap());
    let (tx, mut rx) = mpsc::unbounded_channel();
    chat.attach_outbound_with_server_generation(tx.clone(), Some(1));
    Arc::clone(&chat)
        .handle_submit(submit.clone(), tx.clone())
        .await;
    let first = rx.recv().await.unwrap().into_text().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&first).unwrap()["error"],
        "invalid_request"
    );

    submit.bot_prompt = Some("职责-A".into());
    for (i, text) in ["first", "second"].into_iter().enumerate() {
        submit.request_id = format!("req_bot_prompt_turn_{i}");
        submit.allow_create_session = i == 0;
        submit.text = text.into();
        for replay in [false, true] {
            tokio::time::timeout(
                Duration::from_secs(8),
                Arc::clone(&chat).handle_submit(submit.clone(), tx.clone()),
            )
            .await
            .unwrap();
            let mut ack = false;
            let mut terminal = false;
            while let Ok(frame) = rx.try_recv() {
                let raw = frame.into_text().unwrap();
                assert!(!raw.contains("职责-A"));
                let frame: Value = serde_json::from_str(&raw).unwrap();
                if frame["type"] == "chat_ack" {
                    assert_eq!(
                        frame["ok"], true,
                        "i={i} replay={replay}: {}",
                        frame["error"]
                    );
                    ack = true;
                }
                terminal |= frame["event"]["status"] == "succeeded";
            }
            assert!(ack);
            assert_eq!(terminal, !replay);
        }
    }
    chat.shutdown().await;
}

pub fn assert_inputs(inputs: Vec<Value>) {
    assert_eq!(
        inputs,
        [
            r#"{"bot_prompt":"职责-A","user_message":"first"}"#,
            r#"{"bot_prompt":"职责-A","user_message":"second"}"#,
        ]
    );
}
