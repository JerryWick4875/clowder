//! Explicit chat submission commands.
//!
//! A submit is one HTTPS POST. Network failure is reported as uncertain and is
//! never retried because the client cannot know whether the Daemon accepted it.

mod start;

use crate::args::parse_args;
use crate::http::client;
use crate::{EXIT_AUTH, EXIT_DEVICE, EXIT_NETWORK, EXIT_OK, EXIT_USAGE, profile, query};
use rand::{RngCore, rngs::OsRng};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;

const FLAGS: [&str; 15] = [
    "profile",
    "profile-file",
    "ca-cert",
    "request-id",
    "key",
    "session",
    "environment",
    "instance",
    "directory",
    "canonical-directory",
    "generation",
    "provider",
    "model",
    "variant",
    "text",
];
const REQUEST_ID_MIN: usize = 16;
const REQUEST_ID_MAX: usize = 128;
const MAX_CHAT_TEXT_BYTES: usize = 6000;

fn output(value: &Value, token: Option<&str>) {
    println!("{}", query::render(value, token));
}

fn random_identifier(prefix: &str) -> String {
    let mut bytes = [0_u8; 24];
    OsRng.fill_bytes(&mut bytes);
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(encoded, "{byte:02x}");
    }
    format!("{prefix}_{encoded}")
}

fn valid_request_id(value: &str) -> bool {
    (REQUEST_ID_MIN..=REQUEST_ID_MAX).contains(&value.chars().count())
        && query::strict_identifier(value)
}

fn valid_key(value: &str) -> bool {
    (1..=200).contains(&value.chars().count()) && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn valid_label(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.chars().count() <= max && !value.chars().any(char::is_control)
}

fn invalid(flags: &BTreeMap<String, String>, command: &str, name: &str) -> bool {
    let allowed: &[&str] = if command == "start" {
        &[
            "profile",
            "profile-file",
            "ca-cert",
            "key",
            "environment",
            "instance",
            "directory",
            "provider",
            "model",
            "variant",
            "text",
        ]
    } else if command == "submit" {
        &[
            "profile",
            "profile-file",
            "ca-cert",
            "request-id",
            "key",
            "environment",
            "instance",
            "directory",
            "canonical-directory",
            "generation",
            "provider",
            "model",
            "variant",
            "text",
        ]
    } else {
        &[
            "profile",
            "profile-file",
            "ca-cert",
            "request-id",
            "key",
            "session",
            "generation",
            "text",
        ]
    };
    flags.keys().any(|flag| !allowed.contains(&flag.as_str())) || name.is_empty()
}

fn required<'a>(flags: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    flags
        .get(name)
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
}

fn prepare(
    command: &str,
    flags: &BTreeMap<String, String>,
) -> Result<(BTreeMap<String, Value>, String), &'static str> {
    let request_id = match flags.get("request-id") {
        Some(value) if valid_request_id(value) => value.to_owned(),
        Some(_) => return Err("invalid_request_id"),
        None => random_identifier("req"),
    };
    let key = match flags.get("key") {
        Some(value) if valid_key(value) => value.to_owned(),
        Some(_) => return Err("invalid_idempotency_key"),
        None => random_identifier("key"),
    };
    let text = required(flags, "text").ok_or("invalid_text")?;
    if text.trim().is_empty()
        || text.len() > MAX_CHAT_TEXT_BYTES
        || text.chars().any(|character| {
            character == '\0'
                || (character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
        })
    {
        return Err("invalid_text");
    }
    let mut body = BTreeMap::from([
        ("request_id".into(), json!(request_id)),
        ("text".into(), json!(text)),
    ]);
    if command == "start" {
        start::validate(flags)?;
    } else {
        add_target(command, flags, &mut body)?;
    }
    Ok((body, key))
}

fn add_target(
    command: &str,
    flags: &BTreeMap<String, String>,
    body: &mut BTreeMap<String, Value>,
) -> Result<(), &'static str> {
    let generation = flags
        .get("generation")
        .and_then(|value| query::positive_u64(value))
        .ok_or("invalid_generation")?;
    body.insert("connection_generation".into(), json!(generation));
    if command == "submit" {
        for name in [
            "environment",
            "instance",
            "directory",
            "canonical-directory",
        ] {
            if required(flags, name).is_none() {
                return Err("invalid_target");
            }
        }
        let environment = required(flags, "environment").unwrap();
        let instance = required(flags, "instance").unwrap();
        let directory = required(flags, "directory").unwrap();
        let canonical = required(flags, "canonical-directory").unwrap();
        if !query::strict_identifier(environment)
            || !query::valid_instance_id(instance)
            || !query::valid_directory(directory)
            || !query::valid_directory(canonical)
        {
            return Err("invalid_target");
        }
        let provider = required(flags, "provider").ok_or("missing_provider")?;
        let model = required(flags, "model").ok_or("missing_model")?;
        let variant = flags
            .get("variant")
            .map(String::as_str)
            .unwrap_or("default");
        if !valid_label(provider, 256) || !valid_label(model, 256) || !valid_label(variant, 128) {
            return Err("invalid_model");
        }
        body.insert("environment_id".into(), json!(environment));
        body.insert("instance_id".into(), json!(instance));
        body.insert("directory".into(), json!(directory));
        body.insert("canonical_directory".into(), json!(canonical));
        body.insert(
            "model".into(),
            json!({"provider_id": provider, "id": model, "variant": variant}),
        );
    } else {
        let session = required(flags, "session").ok_or("missing_session")?;
        if !query::strict_identifier(session) {
            return Err("invalid_session");
        }
        body.insert("session_id".into(), json!(session));
    }
    Ok(())
}

pub async fn run(args: &[String]) -> i32 {
    let Ok((positionals, mut flags)) = parse_args(args, &FLAGS) else {
        output(&json!({"error":"invalid_arguments"}), None);
        return EXIT_USAGE;
    };
    if positionals.len() != 1 || !matches!(positionals[0].as_str(), "submit" | "continue" | "start")
    {
        output(&json!({"error":"invalid_arguments"}), None);
        return EXIT_USAGE;
    }
    let command = positionals[0].as_str();
    let Some(name) = flags.get("profile") else {
        output(&json!({"error":"missing_profile"}), None);
        return EXIT_USAGE;
    };
    if invalid(&flags, command, name) {
        output(&json!({"error":"invalid_arguments"}), None);
        return EXIT_USAGE;
    }
    let (mut body, key) = match prepare(command, &flags) {
        Ok(value) => value,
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
    if command == "start" {
        if let Err(error) = start::resolve(&mut flags, &http, &profile).await {
            output(&error.body, Some(&profile.token));
            return error.exit_code;
        }
        if let Err(error) = add_target("submit", &flags, &mut body) {
            output(&json!({"error":error}), Some(&profile.token));
            return EXIT_DEVICE;
        }
    }
    let request_id = body["request_id"].as_str().unwrap_or_default().to_owned();
    let request = http
        .post(format!(
            "{}/api/sessions",
            profile.server.trim_end_matches('/')
        ))
        .bearer_auth(&profile.token)
        .header("Idempotency-Key", &key)
        .json(&body);
    let Some((status, parsed)) = query::send_raw(request).await else {
        output(
            &json!({"error":"network","request_id":request_id,"state":"uncertain"}),
            Some(&profile.token),
        );
        return EXIT_NETWORK;
    };
    let Some(body) = parsed else {
        let mut error = json!({"error":"invalid_response"});
        if command == "start" {
            error["request_id"] = json!(request_id);
        }
        output(&error, Some(&profile.token));
        return EXIT_DEVICE;
    };
    output(&body, Some(&profile.token));
    if status == StatusCode::UNAUTHORIZED {
        EXIT_AUTH
    } else if status.is_success() {
        EXIT_OK
    } else {
        EXIT_DEVICE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn flags(values: &[(&str, &str)]) -> BTreeMap<String, String> {
        values
            .iter()
            .map(|(key, value)| ((*key).into(), (*value).into()))
            .collect()
    }

    #[test]
    fn submit_validates_before_profile_and_requires_target() {
        let result = prepare("submit", &flags(&[("text", "hello"), ("generation", "0")]));
        assert_eq!(result.unwrap_err(), "invalid_generation");
        let result = prepare("submit", &flags(&[("text", "hello"), ("generation", "1")]));
        assert_eq!(result.unwrap_err(), "invalid_target");
    }

    #[test]
    fn continue_rejects_submit_only_flags_and_invalid_key() {
        let values = flags(&[
            ("text", "hello"),
            ("generation", "1"),
            ("session", "ses_123456789012"),
            ("provider", "x"),
        ]);
        assert!(invalid(&values, "continue", "default"));
        let values = flags(&[
            ("text", "hello"),
            ("generation", "1"),
            ("session", "ses_123456789012"),
            ("key", "中文"),
        ]);
        assert_eq!(
            prepare("continue", &values).unwrap_err(),
            "invalid_idempotency_key"
        );
    }

    #[test]
    fn generated_identifiers_have_random_safe_lengths() {
        let id = random_identifier("req");
        assert!(valid_request_id(&id));
        assert!(valid_key(&random_identifier("key")));
    }

    #[test]
    fn text_validation_matches_server_multiline_contract() {
        let multiline = flags(&[
            ("text", "first line\nsecond\tline\r"),
            ("generation", "1"),
            ("session", "ses_123456789012"),
        ]);
        assert!(prepare("continue", &multiline).is_ok());

        for invalid_text in ["nul\0text", "bell\u{0007}text", &"x".repeat(6001)] {
            let values = flags(&[
                ("text", invalid_text),
                ("generation", "1"),
                ("session", "ses_123456789012"),
            ]);
            assert_eq!(prepare("continue", &values).unwrap_err(), "invalid_text");
        }
    }
}
