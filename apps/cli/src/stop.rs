//! CLI stop command and authoritative five-outcome terminal reconciliation.
//!
//! A stop invocation sends exactly one HTTPS POST to the existing
//! `POST /api/sessions/{id}/stop` route and never retries it. Optional
//! `--wait <seconds>` polls the existing authoritative session detail route
//! without writing: only a persisted `terminal(interrupted)` confirms an
//! interrupt, while `stop_failed`, non-interrupted terminals, pending waits,
//! and transport ambiguity stay distinct outcomes.

use crate::args::parse_args;
use crate::http::client;
use crate::{EXIT_AUTH, EXIT_DEVICE, EXIT_NETWORK, EXIT_OK, EXIT_USAGE, profile, query};
use reqwest::StatusCode;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

const FLAGS: [&str; 6] = [
    "profile",
    "profile-file",
    "ca-cert",
    "session",
    "generation",
    "wait",
];
/// Frozen `--wait` upper bound and poll cadence documented in the CLI README.
const WAIT_MIN_SECS: u64 = 1;
const WAIT_MAX_SECS: u64 = 30;
const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug)]
struct Prepared {
    session: String,
    generation: u64,
    wait: Option<u64>,
}

fn output(value: &Value, token: Option<&str>) {
    query::emit(value, token);
}

fn parse_wait(value: &str) -> Result<u64, &'static str> {
    value
        .parse::<u64>()
        .ok()
        .filter(|parsed| (WAIT_MIN_SECS..=WAIT_MAX_SECS).contains(parsed))
        .ok_or("invalid_wait")
}

fn prepare(
    positionals: &[String],
    flags: &BTreeMap<String, String>,
) -> Result<Prepared, &'static str> {
    if !positionals.is_empty() {
        return Err("invalid_arguments");
    }
    let session = flags.get("session").ok_or("missing_session")?;
    if !query::strict_identifier(session) {
        return Err("invalid_session");
    }
    let generation = flags
        .get("generation")
        .and_then(|value| query::positive_u64(value))
        .ok_or("invalid_generation")?;
    let wait = flags
        .get("wait")
        .map(|value| parse_wait(value))
        .transpose()?;
    Ok(Prepared {
        session: session.clone(),
        generation,
        wait,
    })
}

fn error_code(body: &Value) -> Option<&str> {
    body.as_object()?
        .get("error")?
        .as_str()
        .filter(|code| !code.is_empty())
}

fn accepted_request_id(body: &Value) -> Option<String> {
    let object = body.as_object()?;
    if object.get("state")?.as_str()? != "stop_requested" {
        return None;
    }
    let request_id = object.get("request_id")?.as_str()?;
    query::strict_identifier(request_id).then(|| request_id.to_owned())
}

#[derive(Debug, PartialEq, Eq)]
enum DetailOutcome {
    Pending {
        stop_pending: bool,
    },
    Interrupted {
        error: Option<String>,
    },
    TerminalFailed {
        status: String,
        error: Option<String>,
    },
    StopFailed {
        error: String,
    },
}

fn optional_string(object: &Map<String, Value>, key: &str) -> Result<Option<String>, &'static str> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        _ => Err("invalid_response"),
    }
}

/// Projects only authoritative stop lifecycle facts from session detail.
/// Terminal event wins over an earlier `stop_failed`; unknown terminal status
/// or malformed fields fail closed as `invalid_response`.
fn classify_detail(body: &Value, request_id: &str) -> Result<DetailOutcome, &'static str> {
    let object = body.as_object().ok_or("invalid_response")?;
    let stop_pending = object
        .get("stop_pending")
        .and_then(Value::as_bool)
        .ok_or("invalid_response")?;
    match object.get("active_request_id") {
        Some(Value::Null) | Some(Value::String(_)) => {}
        _ => return Err("invalid_response"),
    }
    let Some(Value::Array(events)) = object.get("events") else {
        return Err("invalid_response");
    };
    let mut terminal: Option<(String, Option<String>)> = None;
    let mut stop_failed: Option<String> = None;
    for event in events {
        let entry = event.as_object().ok_or("invalid_response")?;
        let event_request_id = entry
            .get("request_id")
            .and_then(Value::as_str)
            .ok_or("invalid_response")?;
        let kind = entry
            .get("kind")
            .and_then(Value::as_str)
            .ok_or("invalid_response")?;
        let payload = entry
            .get("event")
            .and_then(Value::as_object)
            .ok_or("invalid_response")?;
        let payload_kind = payload
            .get("kind")
            .and_then(Value::as_str)
            .ok_or("invalid_response")?;
        if payload_kind != kind {
            return Err("invalid_response");
        }
        if event_request_id != request_id {
            continue;
        }
        match kind {
            "terminal" => {
                let status = payload
                    .get("status")
                    .and_then(Value::as_str)
                    .filter(|value| {
                        matches!(
                            *value,
                            "succeeded" | "failed" | "interrupted" | "incomplete"
                        )
                    })
                    .ok_or("invalid_response")?;
                let error = optional_string(payload, "error")?;
                terminal = Some((status.to_owned(), error));
            }
            "stop_failed" => {
                let error = payload
                    .get("error")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .ok_or("invalid_response")?;
                stop_failed = Some(error.to_owned());
            }
            _ => {}
        }
    }
    if let Some((status, error)) = terminal {
        if status == "interrupted" {
            Ok(DetailOutcome::Interrupted { error })
        } else {
            Ok(DetailOutcome::TerminalFailed { status, error })
        }
    } else if let Some(error) = stop_failed {
        Ok(DetailOutcome::StopFailed { error })
    } else {
        Ok(DetailOutcome::Pending { stop_pending })
    }
}

fn emit_uncertain(
    session: &str,
    request_id: Option<&str>,
    error: &str,
    exit_code: i32,
    token: &str,
) -> i32 {
    output(
        &json!({
            "state": "uncertain",
            "session_id": session,
            "request_id": request_id,
            "error": error,
        }),
        Some(token),
    );
    exit_code
}

async fn wait_for_outcome(
    http: &reqwest::Client,
    origin: &str,
    token: &str,
    session: &str,
    request_id: &str,
    wait_secs: u64,
) -> i32 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_secs);
    loop {
        let request = http
            .get(format!("{origin}/api/sessions/{session}"))
            .bearer_auth(token);
        let response = match request.send().await {
            Ok(response) => response,
            Err(_) => {
                return emit_uncertain(session, Some(request_id), "network", EXIT_NETWORK, token);
            }
        };
        let status = response.status();
        let parsed = match response.bytes().await {
            Ok(bytes) => serde_json::from_slice::<Value>(&bytes).ok(),
            Err(_) => None,
        };
        if status == StatusCode::UNAUTHORIZED {
            let code = parsed
                .as_ref()
                .and_then(error_code)
                .unwrap_or("unauthenticated");
            return emit_uncertain(session, Some(request_id), code, EXIT_AUTH, token);
        }
        if !status.is_success() {
            let code = parsed
                .as_ref()
                .and_then(error_code)
                .unwrap_or("invalid_response");
            return emit_uncertain(session, Some(request_id), code, EXIT_DEVICE, token);
        }
        let Some(body) = parsed else {
            return emit_uncertain(
                session,
                Some(request_id),
                "invalid_response",
                EXIT_DEVICE,
                token,
            );
        };
        let outcome = match classify_detail(&body, request_id) {
            Ok(outcome) => outcome,
            Err(error) => {
                return emit_uncertain(session, Some(request_id), error, EXIT_DEVICE, token);
            }
        };
        match outcome {
            DetailOutcome::Interrupted { error } => {
                output(
                    &json!({
                        "state": "interrupted",
                        "session_id": session,
                        "request_id": request_id,
                        "terminal_status": "interrupted",
                        "error": error,
                    }),
                    Some(token),
                );
                return EXIT_OK;
            }
            DetailOutcome::TerminalFailed { status, error } => {
                output(
                    &json!({
                        "state": "failed",
                        "session_id": session,
                        "request_id": request_id,
                        "terminal_status": status,
                        "error": error,
                    }),
                    Some(token),
                );
                return EXIT_DEVICE;
            }
            DetailOutcome::StopFailed { error } => {
                output(
                    &json!({
                        "state": "failed",
                        "session_id": session,
                        "request_id": request_id,
                        "error": error,
                    }),
                    Some(token),
                );
                return EXIT_DEVICE;
            }
            DetailOutcome::Pending { stop_pending } => {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    output(
                        &json!({
                            "state": "unconfirmed",
                            "session_id": session,
                            "request_id": request_id,
                            "stop_pending": stop_pending,
                        }),
                        Some(token),
                    );
                    return EXIT_OK;
                }
                tokio::time::sleep(POLL_INTERVAL.min(deadline - now)).await;
            }
        }
    }
}

pub async fn run(args: &[String]) -> i32 {
    let Ok((positionals, flags)) = parse_args(args, &FLAGS) else {
        output(&json!({"error": "invalid_arguments"}), None);
        return EXIT_USAGE;
    };
    let Some(name) = flags.get("profile") else {
        output(&json!({"error": "missing_profile"}), None);
        return EXIT_USAGE;
    };
    let prepared = match prepare(&positionals, &flags) {
        Ok(prepared) => prepared,
        Err(error) => {
            output(&json!({"error": error}), None);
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
            output(
                &json!({
                    "state": "failed",
                    "session_id": prepared.session,
                    "request_id": null,
                    "error": query::profile_error_code(&error),
                }),
                None,
            );
            return EXIT_AUTH;
        }
    };
    let Ok(http) = client(&profile, flags.get("ca-cert").map(String::as_str)) else {
        output(
            &json!({
                "state": "failed",
                "session_id": prepared.session,
                "request_id": null,
                "error": "client_init_failed",
            }),
            Some(&profile.token),
        );
        return EXIT_NETWORK;
    };
    let origin = profile.server.trim_end_matches('/');
    let response = match http
        .post(format!("{origin}/api/sessions/{}/stop", prepared.session))
        .bearer_auth(&profile.token)
        .json(&json!({"connection_generation": prepared.generation}))
        .send()
        .await
    {
        Ok(response) => response,
        Err(_) => {
            output(
                &json!({
                    "state": "uncertain",
                    "session_id": prepared.session,
                    "request_id": null,
                    "error": "network",
                }),
                Some(&profile.token),
            );
            return EXIT_NETWORK;
        }
    };
    let status = response.status();
    let parsed = match response.bytes().await {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).ok(),
        Err(_) => None,
    };
    if !status.is_success() {
        let code =
            parsed
                .as_ref()
                .and_then(error_code)
                .unwrap_or(if status == StatusCode::UNAUTHORIZED {
                    "unauthenticated"
                } else {
                    "invalid_response"
                });
        output(
            &json!({
                "state": "failed",
                "session_id": prepared.session,
                "request_id": null,
                "error": code,
            }),
            Some(&profile.token),
        );
        return if status == StatusCode::UNAUTHORIZED {
            EXIT_AUTH
        } else {
            EXIT_DEVICE
        };
    }
    let request_id = if status == StatusCode::ACCEPTED {
        parsed.as_ref().and_then(accepted_request_id)
    } else {
        None
    };
    let Some(request_id) = request_id else {
        output(
            &json!({
                "state": "uncertain",
                "session_id": prepared.session,
                "request_id": null,
                "error": "invalid_response",
            }),
            Some(&profile.token),
        );
        return EXIT_DEVICE;
    };
    let Some(wait_secs) = prepared.wait else {
        output(
            &json!({
                "state": "accepted",
                "session_id": prepared.session,
                "request_id": request_id,
            }),
            Some(&profile.token),
        );
        return EXIT_OK;
    };
    wait_for_outcome(
        &http,
        origin,
        &profile.token,
        &prepared.session,
        &request_id,
        wait_secs,
    )
    .await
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
    fn prepare_validates_session_generation_and_wait_bounds() {
        let valid = prepare(
            &[],
            &flags(&[("session", "ses_demo"), ("generation", "7"), ("wait", "30")]),
        )
        .unwrap();
        assert_eq!(valid.session, "ses_demo");
        assert_eq!(valid.generation, 7);
        assert_eq!(valid.wait, Some(30));

        assert_eq!(
            prepare(
                &["extra".into()],
                &flags(&[("session", "ses_demo"), ("generation", "7")])
            )
            .unwrap_err(),
            "invalid_arguments"
        );
        assert_eq!(
            prepare(&[], &flags(&[("generation", "7")])).unwrap_err(),
            "missing_session"
        );
        assert_eq!(
            prepare(&[], &flags(&[("session", "../x"), ("generation", "7")])).unwrap_err(),
            "invalid_session"
        );
        for generation in ["0", "-1", "seven", ""] {
            assert_eq!(
                prepare(
                    &[],
                    &flags(&[("session", "ses_demo"), ("generation", generation)]),
                )
                .unwrap_err(),
                "invalid_generation",
                "{generation}"
            );
        }
        for wait in ["0", "31", "-1", "soon", ""] {
            assert_eq!(
                prepare(
                    &[],
                    &flags(&[("session", "ses_demo"), ("generation", "7"), ("wait", wait),]),
                )
                .unwrap_err(),
                "invalid_wait",
                "{wait}"
            );
        }
    }

    #[test]
    fn accepted_projection_requires_stop_requested_and_valid_request_id() {
        assert_eq!(
            accepted_request_id(&json!({
                "state": "stop_requested",
                "request_id": "req_stop_fixture_0001",
            })),
            Some("req_stop_fixture_0001".into())
        );
        for invalid in [
            json!([]),
            json!({"state": "accepted", "request_id": "req_stop_fixture_0001"}),
            json!({"state": "stop_requested", "request_id": ""}),
            json!({"state": "stop_requested", "request_id": "bad/id"}),
            json!({"state": "stop_requested"}),
        ] {
            assert_eq!(accepted_request_id(&invalid), None, "{invalid}");
        }
    }

    #[test]
    fn detail_classification_prefers_terminal_and_fails_closed_on_malformed_fields() {
        let request_id = "req_stop_fixture_0001";
        let pending = json!({
            "events": [],
            "stop_pending": true,
            "active_request_id": request_id,
        });
        assert_eq!(
            classify_detail(&pending, request_id).unwrap(),
            DetailOutcome::Pending { stop_pending: true }
        );

        let terminal = json!({
            "events": [
                {
                    "request_id": request_id,
                    "kind": "stop_failed",
                    "event": {"kind": "stop_failed", "error": "not_active"},
                },
                {
                    "request_id": request_id,
                    "kind": "terminal",
                    "event": {"kind": "terminal", "status": "interrupted", "error": "user"},
                },
                {
                    "request_id": "other_request_000001",
                    "kind": "terminal",
                    "event": {"kind": "terminal", "status": "failed", "error": "other"},
                },
            ],
            "stop_pending": false,
            "active_request_id": null,
        });
        assert_eq!(
            classify_detail(&terminal, request_id).unwrap(),
            DetailOutcome::Interrupted {
                error: Some("user".into())
            }
        );

        let failed = json!({
            "events": [{
                "request_id": request_id,
                "kind": "terminal",
                "event": {"kind": "terminal", "status": "failed", "error": "rate_limited"},
            }],
            "stop_pending": false,
            "active_request_id": null,
        });
        assert_eq!(
            classify_detail(&failed, request_id).unwrap(),
            DetailOutcome::TerminalFailed {
                status: "failed".into(),
                error: Some("rate_limited".into()),
            }
        );

        let stop_failed = json!({
            "events": [{
                "request_id": request_id,
                "kind": "stop_failed",
                "event": {"kind": "stop_failed", "error": "conflict"},
            }],
            "stop_pending": false,
            "active_request_id": request_id,
        });
        assert_eq!(
            classify_detail(&stop_failed, request_id).unwrap(),
            DetailOutcome::StopFailed {
                error: "conflict".into()
            }
        );

        for invalid in [
            json!([]),
            json!({"events": "bad", "stop_pending": true, "active_request_id": null}),
            json!({"events": [], "stop_pending": "true", "active_request_id": null}),
            json!({"events": [], "stop_pending": true, "active_request_id": 7}),
            json!({
                "events": [{"request_id": request_id, "kind": "terminal", "event": {"status": "interrupted"}}],
                "stop_pending": false,
                "active_request_id": null,
            }),
            json!({
                "events": [{"request_id": request_id, "kind": "terminal", "event": {"status": "unknown"}}],
                "stop_pending": false,
                "active_request_id": null,
            }),
            json!({
                "events": [{"request_id": request_id, "kind": "stop_failed", "event": {"error": ""}}],
                "stop_pending": false,
                "active_request_id": request_id,
            }),
        ] {
            assert_eq!(
                classify_detail(&invalid, request_id).unwrap_err(),
                "invalid_response",
                "{invalid}"
            );
        }
    }
}
