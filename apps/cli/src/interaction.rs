//! CLI interaction listing and replies.
//!
//! `interaction list` reads the existing authoritative session detail route so
//! callers can refresh persisted interaction state after a reply. `interaction
//! reply` sends exactly one HTTPS POST to the existing interaction REST route;
//! Server owns single-winner arbitration and the CLI never retries or derives a
//! second state machine.

use crate::args::parse_args;
use crate::http::client;
use crate::{EXIT_AUTH, EXIT_DEVICE, EXIT_NETWORK, EXIT_OK, EXIT_USAGE, profile, query};
use reqwest::Method;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;

// Mirrors `clowder_protocol::MAX_INTERACTION_ID_CHARS`,
// `MAX_INTERACTION_STRING_BYTES`, `MAX_INTERACTION_ANSWER_BYTES`, and
// `MAX_QUESTION_OPTIONS`; apps do not depend on each other, so keep both
// bounds in sync.
const MAX_INTERACTION_ID_CHARS: usize = 256;
const MAX_INTERACTION_STRING_BYTES: usize = 8 * 1024;
const MAX_INTERACTION_ANSWER_BYTES: usize = 32 * 1024;
const MAX_INTERACTION_OPTIONS: usize = 64;
const FLAGS: [&str; 8] = [
    "profile",
    "profile-file",
    "ca-cert",
    "session",
    "interaction",
    "decision",
    "answer-json",
    "message",
];
const LIST_FLAGS: [&str; 4] = ["profile", "profile-file", "ca-cert", "session"];
const DECISIONS: [&str; 4] = ["once", "reject", "reply", "cancel"];
/// Authoritative interaction fields emitted by Server's session detail route.
/// Unknown sibling fields are dropped instead of passed through.
const INTERACTION_FIELDS: [&str; 13] = [
    "interaction_id",
    "request_id",
    "environment_id",
    "connection_generation",
    "kind",
    "item_id",
    "state",
    "spec",
    "decision",
    "answer_summary",
    "outcome",
    "created_at",
    "updated_at",
];
const TARGET_CAPABILITY_FIELDS: [&str; 4] = [
    "interactions",
    "supports_interrupt",
    "interrupt_capability",
    "capabilities",
];

fn output(value: &Value, token: Option<&str>) {
    query::emit(value, token);
}

fn allowed_flags(command: &str) -> &'static [&'static str] {
    if command == "list" {
        &LIST_FLAGS
    } else {
        &FLAGS
    }
}

fn valid_interaction_id(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= MAX_INTERACTION_ID_CHARS
        && !value.chars().any(char::is_control)
}

/// Percent-encodes an interaction identifier as one URL path segment. Colon is
/// kept literal because Server derives identifiers as `kind:item_id`; every
/// other non-unreserved byte is escaped so path structure cannot be injected.
fn encode_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b':') {
            encoded.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn bounded_text(value: &str) -> bool {
    value.len() <= MAX_INTERACTION_STRING_BYTES
        && !value
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
}

/// Validates only the syntactic answer shape shared by Server's protocol
/// validation. Semantic rules (required fields, option membership, custom
/// answers, kind/decision compatibility) stay authoritative on Server.
fn parse_answer(raw: &str) -> Result<Value, &'static str> {
    let parsed: Value = serde_json::from_str(raw).map_err(|_| "invalid_answer")?;
    let Value::Object(entries) = &parsed else {
        return Err("invalid_answer");
    };
    let mut total = 0usize;
    for (key, value) in entries {
        if !valid_interaction_id(key) || !bounded_text(key) {
            return Err("invalid_answer");
        }
        total = total.saturating_add(key.len());
        match value {
            Value::String(text) => {
                if !bounded_text(text) {
                    return Err("invalid_answer");
                }
                total = total.saturating_add(text.len());
            }
            Value::Array(options) => {
                if options.len() > MAX_INTERACTION_OPTIONS {
                    return Err("invalid_answer");
                }
                for option in options {
                    let Value::String(text) = option else {
                        return Err("invalid_answer");
                    };
                    if !bounded_text(text) {
                        return Err("invalid_answer");
                    }
                    total = total.saturating_add(text.len());
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => {
                return Err("invalid_answer");
            }
        }
        if total > MAX_INTERACTION_ANSWER_BYTES {
            return Err("invalid_answer");
        }
    }
    Ok(parsed)
}

#[derive(Debug)]
enum Prepared {
    List {
        session: String,
    },
    Reply {
        session: String,
        interaction: String,
        body: Value,
    },
}

fn prepare(command: &str, flags: &BTreeMap<String, String>) -> Result<Prepared, &'static str> {
    let session = flags.get("session").ok_or("missing_session")?;
    if !query::strict_identifier(session) {
        return Err("invalid_session");
    }
    if command == "list" {
        return Ok(Prepared::List {
            session: session.clone(),
        });
    }
    let interaction = flags.get("interaction").ok_or("missing_interaction")?;
    if !valid_interaction_id(interaction) {
        return Err("invalid_interaction");
    }
    let decision = flags.get("decision").ok_or("missing_decision")?;
    if !DECISIONS.contains(&decision.as_str()) {
        return Err("invalid_decision");
    }
    let mut body = Map::new();
    body.insert("decision".into(), json!(decision));
    if let Some(raw_answer) = flags.get("answer-json") {
        body.insert("answer".into(), parse_answer(raw_answer)?);
    }
    if let Some(message) = flags.get("message") {
        if !bounded_text(message) {
            return Err("invalid_message");
        }
        body.insert("message".into(), json!(message));
    }
    Ok(Prepared::Reply {
        session: session.clone(),
        interaction: interaction.clone(),
        body: Value::Object(body),
    })
}

fn pick_fields(object: &Map<String, Value>, fields: &[&str]) -> Map<String, Value> {
    let mut projected = Map::new();
    for field in fields {
        if let Some(value) = object.get(*field) {
            projected.insert((*field).to_owned(), value.clone());
        }
    }
    projected
}

/// Keeps only the authoritative fields from `GET /api/sessions/{id}` needed to
/// inspect and refresh interactions. Unknown top-level, per-interaction, and
/// target-capability fields are ignored; missing or mistyped fields fail closed
/// as `invalid_response`.
fn project_list(body: &Value, session: &str) -> Result<Value, &'static str> {
    let object = body.as_object().ok_or("invalid_response")?;
    let Some(Value::Array(interactions)) = object.get("interactions") else {
        return Err("invalid_response");
    };
    let mut projected_interactions = Vec::with_capacity(interactions.len());
    for interaction in interactions {
        let Some(item) = interaction.as_object() else {
            return Err("invalid_response");
        };
        if item
            .get("interaction_id")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
            || item.get("state").and_then(Value::as_str).is_none()
        {
            return Err("invalid_response");
        }
        projected_interactions.push(Value::Object(pick_fields(item, &INTERACTION_FIELDS)));
    }
    let pending = object
        .get("pending_interaction_count")
        .and_then(Value::as_u64)
        .ok_or("invalid_response")?;
    let Some(Value::Object(capabilities)) = object.get("target_capabilities") else {
        return Err("invalid_response");
    };
    Ok(json!({
        "session_id": session,
        "pending_interaction_count": pending,
        "interactions": projected_interactions,
        "target_capabilities": Value::Object(pick_fields(capabilities, &TARGET_CAPABILITY_FIELDS)),
    }))
}

pub async fn run(args: &[String]) -> i32 {
    let Ok((positionals, flags)) = parse_args(args, &FLAGS) else {
        output(&json!({"error":"invalid_arguments"}), None);
        return EXIT_USAGE;
    };
    if positionals.len() != 1 || !matches!(positionals[0].as_str(), "list" | "reply") {
        output(&json!({"error":"invalid_arguments"}), None);
        return EXIT_USAGE;
    }
    let command = positionals[0].as_str();
    let Some(name) = flags.get("profile") else {
        output(&json!({"error":"missing_profile"}), None);
        return EXIT_USAGE;
    };
    if flags
        .keys()
        .any(|flag| !allowed_flags(command).contains(&flag.as_str()))
    {
        output(&json!({"error":"invalid_arguments"}), None);
        return EXIT_USAGE;
    }
    let prepared = match prepare(command, &flags) {
        Ok(prepared) => prepared,
        Err(error) => {
            output(&json!({"error":error}), None);
            return EXIT_USAGE;
        }
    };
    let path = flags
        .get("profile-file")
        .map(PathBuf::from)
        .unwrap_or_else(profile::default_path);
    let profile = match profile::load(&path, name) {
        Ok(profile) => profile,
        Err(error) => {
            output(&json!({"error":query::profile_error_code(&error)}), None);
            return EXIT_AUTH;
        }
    };
    let Ok(http) = client(&profile, flags.get("ca-cert").map(String::as_str)) else {
        output(&json!({"error":"client_init_failed"}), Some(&profile.token));
        return EXIT_NETWORK;
    };
    let origin = profile.server.trim_end_matches('/');
    let session = match &prepared {
        Prepared::List { session } | Prepared::Reply { session, .. } => session.as_str(),
    };
    let request = match &prepared {
        Prepared::List { .. } => http
            .request(Method::GET, format!("{origin}/api/sessions/{session}"))
            .bearer_auth(&profile.token),
        Prepared::Reply {
            interaction, body, ..
        } => http
            .post(format!(
                "{origin}/api/sessions/{session}/interactions/{}/reply",
                encode_segment(interaction)
            ))
            .bearer_auth(&profile.token)
            .json(body),
    };
    let outcome = query::send(request, &profile.token).await;
    if outcome.exit_code == EXIT_OK && matches!(&prepared, Prepared::List { .. }) {
        return match project_list(&outcome.body, session) {
            Ok(projected) => {
                output(&projected, outcome.token.as_deref());
                EXIT_OK
            }
            Err(error) => {
                output(&json!({"error":error}), outcome.token.as_deref());
                EXIT_DEVICE
            }
        };
    }
    output(&outcome.body, outcome.token.as_deref());
    outcome.exit_code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(values: &[(&str, &str)]) -> BTreeMap<String, String> {
        values
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn prepare_builds_list_and_reply_plans_without_network() {
        match prepare("list", &flags(&[("session", "ses_demo")])).unwrap() {
            Prepared::List { session } => assert_eq!(session, "ses_demo"),
            Prepared::Reply { .. } => panic!("expected list"),
        }
        match prepare(
            "reply",
            &flags(&[
                ("session", "ses_demo"),
                ("interaction", "question:frm_race"),
                ("decision", "reply"),
                ("answer-json", r#"{"color":"blue","colors":["red"]}"#),
            ]),
        )
        .unwrap()
        {
            Prepared::Reply {
                session,
                interaction,
                body,
            } => {
                assert_eq!(session, "ses_demo");
                assert_eq!(interaction, "question:frm_race");
                assert_eq!(body["decision"], "reply");
                assert_eq!(body["answer"]["color"], "blue");
                assert_eq!(body["answer"]["colors"], serde_json::json!(["red"]));
                assert!(body.get("message").is_none());
            }
            Prepared::List { .. } => panic!("expected reply"),
        }
        let with_message = prepare(
            "reply",
            &flags(&[
                ("session", "ses_demo"),
                ("interaction", "permission:per_race"),
                ("decision", "reject"),
                ("message", "not now"),
            ]),
        )
        .unwrap();
        let Prepared::Reply { body, .. } = with_message else {
            panic!("expected reply");
        };
        assert_eq!(body["message"], "not now");
    }

    #[test]
    fn local_validation_rejects_invalid_identifiers_decisions_answers_and_messages() {
        let base = flags(&[
            ("session", "ses_demo"),
            ("interaction", "permission:per_race"),
            ("decision", "once"),
        ]);
        assert_eq!(
            prepare(
                "reply",
                &flags(&[("interaction", "x"), ("decision", "once")])
            )
            .unwrap_err(),
            "missing_session"
        );
        assert_eq!(
            prepare(
                "reply",
                &flags(&[("session", "../x"), ("decision", "once")])
            )
            .unwrap_err(),
            "invalid_session"
        );
        let mut missing = base.clone();
        missing.remove("interaction");
        assert_eq!(
            prepare("reply", &missing).unwrap_err(),
            "missing_interaction"
        );
        let mut control = base.clone();
        control.insert("interaction".into(), "permission\nper_race".into());
        assert_eq!(
            prepare("reply", &control).unwrap_err(),
            "invalid_interaction"
        );
        let mut missing_decision = base.clone();
        missing_decision.remove("decision");
        assert_eq!(
            prepare("reply", &missing_decision).unwrap_err(),
            "missing_decision"
        );
        let mut decision = base.clone();
        decision.insert("decision".into(), "always".into());
        assert_eq!(prepare("reply", &decision).unwrap_err(), "invalid_decision");
        for raw in ["[]", "{", r#"{"x":1}"#, r#"{"x":[true]}"#, r#"{"": "v"}"#] {
            let mut answer = base.clone();
            answer.insert("answer-json".into(), raw.into());
            assert_eq!(
                prepare("reply", &answer).unwrap_err(),
                "invalid_answer",
                "{raw}"
            );
        }
        let mut message = base.clone();
        message.insert("message".into(), "bad\u{0007}".into());
        assert_eq!(prepare("reply", &message).unwrap_err(), "invalid_message");
        let mut message = base;
        message.insert(
            "message".into(),
            "x".repeat(MAX_INTERACTION_STRING_BYTES + 1),
        );
        assert_eq!(prepare("reply", &message).unwrap_err(), "invalid_message");
    }

    #[test]
    fn interaction_ids_are_percent_encoded_as_one_path_segment() {
        assert_eq!(encode_segment("permission:per_race"), "permission:per_race");
        assert_eq!(encode_segment("question:a/b c"), "question:a%2Fb%20c");
        assert_eq!(encode_segment("id%2F"), "id%252F");
    }

    #[test]
    fn list_projection_keeps_only_authoritative_interaction_fields() {
        let body = json!({
            "session": {"id": "ses_demo"},
            "interactions": [
                {"interaction_id": "permission:per_race", "state": "pending", "outcome": null}
            ],
            "pending_interaction_count": 1,
            "target_capabilities": {"interactions": ["permission"]},
            "events": [{"secret": "ignored"}],
            "requests": [{"request_id": "req_demo"}]
        });
        let projected = project_list(&body, "ses_demo").unwrap();
        assert_eq!(projected["session_id"], "ses_demo");
        assert_eq!(projected["pending_interaction_count"], 1);
        assert_eq!(
            projected["interactions"],
            json!([{"interaction_id": "permission:per_race", "state": "pending", "outcome": null}])
        );
        assert_eq!(
            projected["target_capabilities"],
            json!({"interactions": ["permission"]})
        );
        assert_eq!(projected.as_object().unwrap().len(), 4);

        for invalid in [
            json!([]),
            json!({"interactions": [], "pending_interaction_count": 0}),
            json!({"interactions": [{"state": "pending"}], "pending_interaction_count": 0, "target_capabilities": {}}),
            json!({"interactions": [{"interaction_id": "x"}], "pending_interaction_count": 0, "target_capabilities": {}}),
            json!({"interactions": "bad", "pending_interaction_count": 0, "target_capabilities": {}}),
            json!({"interactions": [], "pending_interaction_count": -1, "target_capabilities": {}}),
            json!({"interactions": [], "pending_interaction_count": "0", "target_capabilities": {}}),
            json!({"interactions": [], "pending_interaction_count": 0, "target_capabilities": []}),
        ] {
            assert_eq!(
                project_list(&invalid, "ses_demo").unwrap_err(),
                "invalid_response",
                "{invalid}"
            );
        }
    }

    #[test]
    fn list_projection_drops_unknown_nested_interaction_and_capability_fields() {
        let body = json!({
            "session": {"id": "ses_demo"},
            "interactions": [{
                "interaction_id": "question:frm_race",
                "request_id": "req_demo",
                "environment_id": "env_demo",
                "connection_generation": 7,
                "kind": "question",
                "item_id": "frm_race",
                "state": "pending",
                "spec": {"kind": "question", "title": "Choose"},
                "decision": null,
                "answer_summary": null,
                "outcome": null,
                "created_at": 10,
                "updated_at": 20,
                "unknown_sibling": "must not leak",
                "nested_unknown": {"secret": "must not leak"}
            }],
            "pending_interaction_count": 1,
            "target_capabilities": {
                "interactions": ["question"],
                "supports_interrupt": false,
                "interrupt_capability": "unknown",
                "unknown_capability": "must not leak"
            }
        });
        let projected = project_list(&body, "ses_demo").unwrap();
        let item = projected["interactions"][0].as_object().unwrap();
        assert_eq!(item.len(), INTERACTION_FIELDS.len());
        assert_eq!(item["interaction_id"], "question:frm_race");
        assert_eq!(item["spec"]["title"], "Choose");
        assert!(item.get("unknown_sibling").is_none());
        assert!(item.get("nested_unknown").is_none());
        let capabilities = projected["target_capabilities"].as_object().unwrap();
        assert_eq!(capabilities.len(), 3);
        assert!(capabilities.get("unknown_capability").is_none());
        let rendered = serde_json::to_string(&projected).unwrap();
        assert!(!rendered.contains("must not leak"));
    }
}
