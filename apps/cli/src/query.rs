//! Read-only target and session queries with stable JSON and exit codes.
//!
//! Query commands never mutate local or remote state: every request is either
//! an HTTP GET or the server-side read-only target validation route registered
//! under `read_targets`. Tokens stay in the Authorization header and are
//! redacted from any output as a defense-in-depth measure.

use crate::args::parse_args;
use crate::http::client;
use crate::{EXIT_AUTH, EXIT_DEVICE, EXIT_NETWORK, EXIT_OK, EXIT_USAGE, profile};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;

const MAX_ID_CHARS: usize = 200;
const MAX_DIRECTORY_CHARS: usize = 4096;
/// Mirrors Server `CHAT_EVENTS_MAX_LIMIT` (`apps/server/src/db.rs`); apps do not
/// depend on each other, so keep both parser bounds in sync.
const MAX_EVENT_LIMIT: usize = 500;
const MIN_REDACTION_TOKEN_LEN: usize = 16;
const REDACTION_TOKEN_PREFIX: &str = "clw_token_";
const ARGUMENT_FLAGS: [&str; 12] = [
    "profile",
    "profile-file",
    "ca-cert",
    "environment",
    "instance",
    "directory",
    "generation",
    "session",
    "after-seq",
    "before-seq",
    "limit",
    "request",
];

fn redact_string(value: &mut String, token: &str) {
    if value.contains(token) {
        *value = value.replace(token, "[REDACTED]");
    }
}

fn redact_value(value: &mut Value, token: &str) {
    match value {
        Value::String(text) => redact_string(text, token),
        Value::Array(items) => {
            for item in items {
                redact_value(item, token);
            }
        }
        Value::Object(entries) => {
            for item in entries.values_mut() {
                redact_value(item, token);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Only profiles carrying a server-issued `clw_token_` secret of realistic
/// length are redacted. Shorter or unprefixed values are deliberately skipped:
/// a hand-edited or malformed profile token may match substrings of stable
/// machine-readable error codes, and replacing those would corrupt the CLI
/// contract. The trade-off is documented in `apps/cli/README.md`; token echo of
/// a well-formed server-issued secret is still redacted recursively.
fn redactable_secret(token: &str) -> Option<&str> {
    (token.len() >= MIN_REDACTION_TOKEN_LEN && token.starts_with(REDACTION_TOKEN_PREFIX))
        .then_some(token)
}

pub(crate) fn render(value: &Value, token: Option<&str>) -> String {
    match token.and_then(redactable_secret) {
        Some(secret) => {
            let mut redacted = value.clone();
            redact_value(&mut redacted, secret);
            serde_json::to_string(&redacted)
        }
        None => serde_json::to_string(value),
    }
    .unwrap_or_else(|_| "{\"error\":\"serialization\"}".into())
}

pub(crate) fn emit(value: &Value, token: Option<&str>) {
    println!("{}", render(value, token));
}

pub(crate) fn strict_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= MAX_ID_CHARS
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Mirrors `clowder_protocol::is_valid_instance_id`; duplicated locally so the
/// CLI keeps its current dependency set.
pub(crate) fn valid_instance_id(value: &str) -> bool {
    let count = value.chars().count();
    (1..=64).contains(&count)
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

pub(crate) fn valid_directory(value: &str) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= MAX_DIRECTORY_CHARS
        && !value.chars().any(char::is_control)
}

pub(crate) fn positive_u64(value: &str) -> Option<u64> {
    value.parse::<u64>().ok().filter(|parsed| *parsed > 0)
}

fn parse_after_seq(value: &str) -> Result<i64, &'static str> {
    value
        .parse::<i64>()
        .ok()
        .filter(|parsed| *parsed >= 0)
        .ok_or("invalid_cursor")
}

fn parse_before_seq(value: &str) -> Result<i64, &'static str> {
    value
        .parse::<i64>()
        .ok()
        .filter(|parsed| *parsed >= 1)
        .ok_or("invalid_cursor")
}

fn parse_limit(value: &str) -> Result<usize, &'static str> {
    value
        .parse::<usize>()
        .ok()
        .filter(|parsed| (1..=MAX_EVENT_LIMIT).contains(parsed))
        .ok_or("invalid_limit")
}

#[derive(Debug)]
pub(crate) struct Prepared {
    method: Method,
    route: String,
    body: Option<Value>,
}

fn allowed_flags(command: &str) -> Option<&'static [&'static str]> {
    const PROFILE: &[&str] = &["profile", "profile-file", "ca-cert"];
    match command {
        "environments" | "sessions" => Some(PROFILE),
        "schedulability" | "instances" => {
            Some(&["profile", "profile-file", "ca-cert", "environment"])
        }
        "target-check" => Some(&[
            "profile",
            "profile-file",
            "ca-cert",
            "environment",
            "instance",
            "directory",
            "generation",
        ]),
        "session" => Some(&["profile", "profile-file", "ca-cert", "session"]),
        "request-state" => Some(&["profile", "profile-file", "ca-cert", "request"]),
        "session-events" => Some(&[
            "profile",
            "profile-file",
            "ca-cert",
            "session",
            "after-seq",
            "before-seq",
            "limit",
        ]),
        _ => None,
    }
}

pub(crate) fn prepare(
    command: &str,
    flags: &BTreeMap<String, String>,
) -> Result<Prepared, &'static str> {
    let Some(allowed) = allowed_flags(command) else {
        return Err("unknown_query");
    };
    if flags.keys().any(|name| !allowed.contains(&name.as_str())) {
        return Err("invalid_arguments");
    }
    match command {
        "environments" => Ok(Prepared {
            method: Method::GET,
            route: "/api/environments".into(),
            body: None,
        }),
        "schedulability" => {
            let environment = flags.get("environment").ok_or("invalid_environment")?;
            if !strict_identifier(environment) {
                return Err("invalid_environment");
            }
            Ok(Prepared {
                method: Method::GET,
                route: format!("/api/environments/{environment}/schedulability"),
                body: None,
            })
        }
        "instances" => {
            let environment = flags.get("environment").ok_or("invalid_environment")?;
            if !strict_identifier(environment) {
                return Err("invalid_environment");
            }
            Ok(Prepared {
                method: Method::GET,
                route: format!("/api/environments/{environment}/instances"),
                body: None,
            })
        }
        "target-check" => {
            let environment = flags.get("environment").ok_or("invalid_environment")?;
            if !strict_identifier(environment) {
                return Err("invalid_environment");
            }
            let directory = flags.get("directory").ok_or("missing_directory")?;
            if !valid_directory(directory) {
                return Err("invalid_directory");
            }
            let instance = flags.get("instance").ok_or("missing_instance")?;
            if !valid_instance_id(instance) {
                return Err("invalid_instance");
            }
            let generation = flags
                .get("generation")
                .and_then(|value| positive_u64(value))
                .ok_or("invalid_generation")?;
            Ok(Prepared {
                method: Method::POST,
                route: format!("/api/environments/{environment}/target/check"),
                body: Some(json!({
                    "directory": directory,
                    "instance_id": instance,
                    "connection_generation": generation,
                })),
            })
        }
        "sessions" => Ok(Prepared {
            method: Method::GET,
            route: "/api/sessions".into(),
            body: None,
        }),
        "session" => {
            let session = flags.get("session").ok_or("missing_session")?;
            if !strict_identifier(session) {
                return Err("invalid_session");
            }
            Ok(Prepared {
                method: Method::GET,
                route: format!("/api/sessions/{session}"),
                body: None,
            })
        }
        "request-state" => {
            let request = flags.get("request").ok_or("missing_request")?;
            if !strict_identifier(request) {
                return Err("invalid_request");
            }
            Ok(Prepared {
                method: Method::GET,
                route: format!("/api/requests/{request}"),
                body: None,
            })
        }
        "session-events" => {
            let session = flags.get("session").ok_or("missing_session")?;
            if !strict_identifier(session) {
                return Err("invalid_session");
            }
            let after_seq = flags
                .get("after-seq")
                .map(|value| parse_after_seq(value))
                .transpose()?;
            let before_seq = flags
                .get("before-seq")
                .map(|value| parse_before_seq(value))
                .transpose()?;
            if after_seq.is_some() && before_seq.is_some() {
                return Err("invalid_cursor");
            }
            let limit = flags
                .get("limit")
                .map(|value| parse_limit(value))
                .transpose()?;
            let mut params = Vec::new();
            if let Some(cursor) = after_seq {
                params.push(format!("after_seq={cursor}"));
            }
            if let Some(cursor) = before_seq {
                params.push(format!("before_seq={cursor}"));
            }
            if let Some(limit) = limit {
                params.push(format!("limit={limit}"));
            }
            let query = if params.is_empty() {
                String::new()
            } else {
                format!("?{}", params.join("&"))
            };
            Ok(Prepared {
                method: Method::GET,
                route: format!("/api/sessions/{session}/events{query}"),
                body: None,
            })
        }
        _ => Err("unknown_query"),
    }
}

pub(crate) fn profile_error_code(error: &str) -> &'static str {
    match error {
        "profile_not_found"
        | "profile_invalid"
        | "profile_permissions_invalid"
        | "profile_not_regular"
        | "profile_path_unsafe"
        | "profile_parent_unsafe"
        | "https_origin_required"
        | "invalid_token"
        | "invalid_profile_name" => match error {
            "profile_not_found" => "profile_not_found",
            "profile_invalid" => "profile_invalid",
            "profile_permissions_invalid" => "profile_permissions_invalid",
            "profile_not_regular" => "profile_not_regular",
            "profile_path_unsafe" => "profile_path_unsafe",
            "profile_parent_unsafe" => "profile_parent_unsafe",
            "https_origin_required" => "https_origin_required",
            "invalid_token" => "invalid_token",
            _ => "invalid_profile_name",
        },
        _ => "profile_unavailable",
    }
}

/// Result of one HTTP execution before JSON rendering. Query, recovery, and
/// interaction callers consume the same outcome so error mapping, exit codes,
/// token redaction, and timeout/CA behavior stay in one implementation.
pub(crate) struct Outcome {
    pub exit_code: i32,
    pub body: Value,
    pub token: Option<String>,
}

impl Outcome {
    pub(crate) fn error(exit_code: i32, code: &'static str, token: Option<&str>) -> Self {
        Self {
            exit_code,
            body: json!({"error": code}),
            token: token.map(str::to_owned),
        }
    }
}

/// Sends one HTTP request and returns `(status, parsed JSON)` so query,
/// recovery, interaction, and stop callers share transport, body-read, and
/// JSON-parse handling. `None` means the request failed before a response
/// arrived (network/TLS); `Some((_, None))` means a response arrived but its
/// body could not be read or was not JSON.
pub(crate) async fn send_raw(
    request: reqwest::RequestBuilder,
) -> Option<(StatusCode, Option<Value>)> {
    let response = request.send().await.ok()?;
    let status = response.status();
    let parsed = match response.bytes().await {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).ok(),
        Err(_) => None,
    };
    Some((status, parsed))
}

/// Sends one prepared HTTPS request and maps transport, status, and JSON
/// failures to the shared CLI outcome. Query, recovery, and interaction
/// callers reuse this single implementation.
pub(crate) async fn send(request: reqwest::RequestBuilder, token: &str) -> Outcome {
    match send_raw(request).await {
        Some((status, parsed)) => {
            let invalid_response = parsed.is_none();
            let body = parsed.unwrap_or_else(|| json!({"error":"invalid_response"}));
            let exit_code = if status == StatusCode::UNAUTHORIZED {
                EXIT_AUTH
            } else if status.is_success() && !invalid_response {
                EXIT_OK
            } else {
                EXIT_DEVICE
            };
            Outcome {
                exit_code,
                body,
                token: Some(token.to_owned()),
            }
        }
        None => Outcome::error(EXIT_NETWORK, "network", Some(token)),
    }
}

async fn execute(command: &str, flags: &BTreeMap<String, String>) -> Outcome {
    let Some(name) = flags.get("profile") else {
        return Outcome::error(EXIT_USAGE, "missing_profile", None);
    };
    let prepared = match prepare(command, flags) {
        Ok(prepared) => prepared,
        Err(error) => return Outcome::error(EXIT_USAGE, error, None),
    };
    let path = flags
        .get("profile-file")
        .map(PathBuf::from)
        .unwrap_or_else(profile::default_path);
    let profile = match profile::load(&path, name) {
        Ok(profile) => profile,
        Err(error) => {
            return Outcome::error(EXIT_AUTH, profile_error_code(&error), None);
        }
    };
    let Ok(http) = client(&profile, flags.get("ca-cert").map(String::as_str)) else {
        return Outcome::error(EXIT_NETWORK, "client_init_failed", Some(&profile.token));
    };
    send_prepared(prepared, &http, &profile).await
}

pub(crate) async fn send_prepared(
    prepared: Prepared,
    http: &reqwest::Client,
    profile: &profile::Profile,
) -> Outcome {
    let mut request = http
        .request(
            prepared.method,
            format!("{}{}", profile.server.trim_end_matches('/'), prepared.route),
        )
        .bearer_auth(&profile.token);
    if let Some(body) = prepared.body {
        request = request.json(&body);
    }
    send(request, &profile.token).await
}

/// Consumes S2-3a's authoritative read-only request-state query without adding
/// a second route or store path.
pub(crate) async fn request_state(flags: &BTreeMap<String, String>) -> Outcome {
    execute("request-state", flags).await
}

pub async fn run(args: &[String]) -> i32 {
    let Ok((positionals, flags)) = parse_args(args, &ARGUMENT_FLAGS) else {
        emit(&json!({"error":"invalid_arguments"}), None);
        return EXIT_USAGE;
    };
    let Some(command) = positionals.first().map(String::as_str) else {
        emit(&json!({"error":"missing_query"}), None);
        return EXIT_USAGE;
    };
    if positionals.len() != 1 {
        emit(&json!({"error":"invalid_arguments"}), None);
        return EXIT_USAGE;
    }
    let outcome = execute(command, &flags).await;
    emit(&outcome.body, outcome.token.as_deref());
    outcome.exit_code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn query_plans_only_use_read_routes_and_never_embed_identifiers_in_query_root() {
        assert_eq!(
            prepare("environments", &flags(&[])).unwrap().route,
            "/api/environments"
        );
        assert_eq!(
            prepare("instances", &flags(&[("environment", "env_demo")]))
                .unwrap()
                .route,
            "/api/environments/env_demo/instances"
        );
        assert_eq!(
            prepare("sessions", &flags(&[])).unwrap().route,
            "/api/sessions"
        );
        assert_eq!(
            prepare("session", &flags(&[("session", "ses_demo")]))
                .unwrap()
                .route,
            "/api/sessions/ses_demo"
        );
        let events = prepare(
            "session-events",
            &flags(&[("session", "ses_demo"), ("after-seq", "5"), ("limit", "50")]),
        )
        .unwrap();
        assert_eq!(events.method, Method::GET);
        assert_eq!(
            events.route,
            "/api/sessions/ses_demo/events?after_seq=5&limit=50"
        );
        let request_state = prepare("request-state", &flags(&[("request", "req_demo")])).unwrap();
        assert_eq!(request_state.method, Method::GET);
        assert_eq!(request_state.route, "/api/requests/req_demo");
        let check = prepare(
            "target-check",
            &flags(&[
                ("environment", "env_demo"),
                ("instance", "main"),
                ("directory", "/workspace/project"),
                ("generation", "7"),
            ]),
        )
        .unwrap();
        assert_eq!(check.method, Method::POST);
        assert_eq!(check.route, "/api/environments/env_demo/target/check");
    }

    #[test]
    fn unknown_queries_and_browsing_arguments_fail_before_any_request_plan() {
        for command in ["files", "directories", "browse", "stop", "submit"] {
            assert_eq!(prepare(command, &flags(&[])).unwrap_err(), "unknown_query");
        }
        assert_eq!(
            prepare("environments", &flags(&[("directory", "/etc")])).unwrap_err(),
            "invalid_arguments"
        );
        assert_eq!(
            prepare(
                "target-check",
                &flags(&[
                    ("environment", "env_demo"),
                    ("instance", "main"),
                    ("directory", "   "),
                    ("generation", "1"),
                ]),
            )
            .unwrap_err(),
            "invalid_directory"
        );
        assert_eq!(
            prepare(
                "target-check",
                &flags(&[
                    ("environment", "env_demo"),
                    ("instance", "../escape"),
                    ("directory", "/workspace/project"),
                    ("generation", "1"),
                ]),
            )
            .unwrap_err(),
            "invalid_instance"
        );
        assert_eq!(
            prepare(
                "session-events",
                &flags(&[
                    ("session", "ses_demo"),
                    ("after-seq", "1"),
                    ("before-seq", "2")
                ]),
            )
            .unwrap_err(),
            "invalid_cursor"
        );
        assert_eq!(
            prepare(
                "session-events",
                &flags(&[("session", "ses_demo"), ("limit", "501")]),
            )
            .unwrap_err(),
            "invalid_limit"
        );
    }

    #[test]
    fn token_redaction_covers_nested_values() {
        let mut value = json!({
            "echo": "prefix clw_token_fixture suffix",
            "nested": [{"value": "clw_token_fixture"}],
            "safe": "visible",
        });
        redact_value(&mut value, "clw_token_fixture");
        let rendered = serde_json::to_string(&value).unwrap();
        assert!(!rendered.contains("clw_token_fixture"));
        assert!(rendered.contains("[REDACTED]"));
        assert!(rendered.contains("visible"));
    }

    #[test]
    fn strict_identifier_and_validation_reject_dot_segments() {
        assert!(strict_identifier("env_demo"));
        assert!(strict_identifier("req-1"));
        for invalid in ["", ".", "..", "../escape", "env/escape", "a.b", "ses\n"] {
            assert!(!strict_identifier(invalid), "{invalid:?}");
        }
        assert!(strict_identifier(&"a".repeat(MAX_ID_CHARS)));
        assert!(!strict_identifier(&"a".repeat(MAX_ID_CHARS + 1)));

        for environment in [".", ".."] {
            for command in ["schedulability", "instances"] {
                assert_eq!(
                    prepare(command, &flags(&[("environment", environment)])).unwrap_err(),
                    "invalid_environment",
                    "{command} {environment}"
                );
            }
            assert_eq!(
                prepare(
                    "target-check",
                    &flags(&[
                        ("environment", environment),
                        ("instance", "main"),
                        ("directory", "/workspace/project"),
                        ("generation", "7"),
                    ]),
                )
                .unwrap_err(),
                "invalid_environment"
            );
        }
        for session in [".", ".."] {
            assert_eq!(
                prepare("session", &flags(&[("session", session)])).unwrap_err(),
                "invalid_session"
            );
            assert_eq!(
                prepare("session-events", &flags(&[("session", session)])).unwrap_err(),
                "invalid_session"
            );
        }
        for request in [".", ".."] {
            assert_eq!(
                prepare("request-state", &flags(&[("request", request)])).unwrap_err(),
                "invalid_request"
            );
        }
    }

    #[test]
    fn short_or_unprefixed_tokens_do_not_corrupt_stable_error_codes() {
        let error = json!({"error": "unauthenticated"});
        assert_eq!(render(&error, Some("e")), r#"{"error":"unauthenticated"}"#);
        let short_prefixed = json!({"detail": "leaked clw_token_short value"});
        assert_eq!(
            render(&short_prefixed, Some("clw_token_short")),
            serde_json::to_string(&short_prefixed).unwrap()
        );
        let unprefixed = json!({"detail": "leaked not-a-server-issued-token value"});
        assert_eq!(
            render(&unprefixed, Some("not-a-server-issued-token")),
            serde_json::to_string(&unprefixed).unwrap()
        );
        let leaked = json!({
            "echo": "prefix clw_token_fixture suffix",
            "nested": [{"value": "clw_token_fixture"}],
            "safe": "visible",
        });
        let rendered = render(&leaked, Some("clw_token_fixture"));
        assert!(!rendered.contains("clw_token_fixture"));
        assert!(rendered.contains("[REDACTED]"));
        assert!(rendered.contains("visible"));
    }

    #[test]
    fn token_redaction_boundary_matches_prefix_and_minimum_length() {
        let exactly_min = "clw_token_123456";
        assert_eq!(exactly_min.len(), MIN_REDACTION_TOKEN_LEN);
        let echoed = json!({"detail": format!("echoed {exactly_min} here")});
        assert_eq!(
            render(&echoed, Some(exactly_min)),
            r#"{"detail":"echoed [REDACTED] here"}"#
        );

        let below_min = "clw_token_12345";
        assert_eq!(below_min.len(), MIN_REDACTION_TOKEN_LEN - 1);
        for skipped in [below_min, "clw_token_", "not_clw_token_123456"] {
            let body = json!({"detail": format!("echoed {skipped} here")});
            assert_eq!(
                render(&body, Some(skipped)),
                serde_json::to_string(&body).unwrap(),
                "{skipped}"
            );
        }
        assert_eq!(
            render(&json!({"error": "invalid_request"}), Some("invalid")),
            r#"{"error":"invalid_request"}"#
        );
    }
}
