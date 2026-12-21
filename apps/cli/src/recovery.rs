//! Read-only recovery queries for uncertain, offline, generation-change, and
//! `needs_verification` situations.
//!
//! The command consumes S2-3a's authoritative `GET /api/requests/{id}` query
//! through the shared query executor. It never sends any write request,
//! approval, retry, account switch, or scope upgrade, and it derives no second
//! request state: the output is a validated projection of Server fields.

use crate::args::parse_args;
use crate::query;
use crate::{EXIT_DEVICE, EXIT_OK, EXIT_USAGE};
use serde_json::{Map, Value, json};

const FLAGS: [&str; 4] = ["profile", "profile-file", "ca-cert", "request"];

fn required_string<'a>(object: &'a Map<String, Value>, key: &str) -> Result<&'a str, &'static str> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or("invalid_response")
}

fn bool_field(object: &Map<String, Value>, key: &str) -> Result<bool, &'static str> {
    object
        .get(key)
        .and_then(Value::as_bool)
        .ok_or("invalid_response")
}

fn nullable_string_field<'a>(
    object: &'a Map<String, Value>,
    key: &str,
) -> Result<&'a Value, &'static str> {
    match object.get(key) {
        Some(value @ Value::Null) => Ok(value),
        Some(value @ Value::String(_)) => Ok(value),
        _ => Err("invalid_response"),
    }
}

fn generation_field(object: &Map<String, Value>) -> Result<Value, &'static str> {
    match object.get("connection_generation") {
        Some(value @ Value::Null) => Ok(value.clone()),
        Some(value) if value.as_u64().is_some() => Ok(value.clone()),
        _ => Err("invalid_response"),
    }
}

/// Validates the authoritative response shape and keeps only the documented
/// recovery contract fields. Unknown fields are ignored so the CLI contract
/// stays stable; missing or mistyped fields fail closed as `invalid_response`.
fn project(body: &Value) -> Result<Value, &'static str> {
    let object = body.as_object().ok_or("invalid_response")?;
    let Some(Value::Object(request)) = object.get("request") else {
        return Err("invalid_response");
    };
    required_string(request, "request_id")?;
    required_string(request, "state")?;
    let session_id = required_string(object, "session_id")?;
    let environment_id = required_string(object, "environment_id")?;
    let connection_generation = generation_field(object)?;
    let needs_verification = bool_field(object, "needs_verification")?;
    let verification_reason = nullable_string_field(object, "verification_reason")?;
    let continuation_available = bool_field(object, "continuation_available")?;
    let continuation_unavailable_reason =
        nullable_string_field(object, "continuation_unavailable_reason")?;
    Ok(json!({
        "request": Value::Object(request.clone()),
        "session_id": session_id,
        "environment_id": environment_id,
        "connection_generation": connection_generation,
        "needs_verification": needs_verification,
        "verification_reason": verification_reason,
        "continuation_available": continuation_available,
        "continuation_unavailable_reason": continuation_unavailable_reason,
    }))
}

pub async fn run(args: &[String]) -> i32 {
    let Ok((positionals, flags)) = parse_args(args, &FLAGS) else {
        query::emit(&json!({"error":"invalid_arguments"}), None);
        return EXIT_USAGE;
    };
    if !positionals.is_empty() {
        query::emit(&json!({"error":"invalid_arguments"}), None);
        return EXIT_USAGE;
    }
    let outcome = query::request_state(&flags).await;
    let token = outcome.token.as_deref();
    if outcome.exit_code != EXIT_OK {
        query::emit(&outcome.body, token);
        return outcome.exit_code;
    }
    match project(&outcome.body) {
        Ok(projected) => {
            query::emit(&projected, token);
            EXIT_OK
        }
        Err(error) => {
            query::emit(&json!({"error": error}), token);
            EXIT_DEVICE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response() -> Value {
        json!({
            "request": {
                "request_id": "req_recovery_demo",
                "session_id": "ses_recovery_demo",
                "state": "uncertain",
                "error": "server_restarted",
                "text": "hello"
            },
            "session_id": "ses_recovery_demo",
            "environment_id": "env_recovery_demo",
            "connection_generation": null,
            "needs_verification": true,
            "verification_reason": "daemon_restarted",
            "continuation_available": false,
            "continuation_unavailable_reason": "session_mapping_missing",
            "future_field": "ignored"
        })
    }

    #[test]
    fn project_preserves_authoritative_fields_without_deriving_new_state() {
        let body = response();
        let projected = project(&body).unwrap();
        assert_eq!(projected["request"], body["request"]);
        assert_eq!(projected["session_id"], "ses_recovery_demo");
        assert_eq!(projected["environment_id"], "env_recovery_demo");
        assert_eq!(projected["connection_generation"], Value::Null);
        assert_eq!(projected["needs_verification"], true);
        assert_eq!(projected["verification_reason"], "daemon_restarted");
        assert_eq!(projected["continuation_available"], false);
        assert_eq!(
            projected["continuation_unavailable_reason"],
            "session_mapping_missing"
        );
        assert_eq!(projected.as_object().unwrap().len(), 8);
        assert!(projected.get("future_field").is_none());
    }

    #[test]
    fn project_fails_closed_on_missing_or_mistyped_response_fields() {
        assert!(project(&response()).is_ok());

        let mut invalid = Vec::new();
        invalid.push(json!([]));
        invalid.push(json!({"request": "not-an-object"}));

        let mut missing_session = response();
        missing_session
            .as_object_mut()
            .unwrap()
            .remove("session_id");
        invalid.push(missing_session);

        let mut empty_request_id = response();
        empty_request_id["request"]["request_id"] = json!("");
        invalid.push(empty_request_id);

        let mut missing_state = response();
        missing_state["request"]
            .as_object_mut()
            .unwrap()
            .remove("state");
        invalid.push(missing_state);

        for (key, value) in [
            ("session_id", json!(7)),
            ("environment_id", json!("")),
            ("connection_generation", json!("7")),
            ("connection_generation", json!(-1)),
            ("needs_verification", json!(1)),
            ("verification_reason", json!(false)),
            ("continuation_available", json!("false")),
            ("continuation_unavailable_reason", json!(0)),
        ] {
            let mut body = response();
            body[key] = value;
            invalid.push(body);
        }

        for body in invalid {
            assert_eq!(project(&body).unwrap_err(), "invalid_response", "{body}");
        }
    }
}
