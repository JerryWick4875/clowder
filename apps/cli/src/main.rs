use clowder_cli::{
    EXIT_AUTH, EXIT_DEVICE, EXIT_NETWORK, EXIT_OK, EXIT_USAGE, args::parse_args, github,
    http::client, interaction, profile, query, recovery, stop, submit,
};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn output(value: Value) {
    println!(
        "{}",
        serde_json::to_string(&value).unwrap_or_else(|_| "{\"error\":\"serialization\"}".into())
    );
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

async fn device_login(args: &[String]) -> i32 {
    let Ok((positionals, flags)) = parse_args(
        args,
        &["server", "profile", "profile-file", "ca-cert", "access"],
    ) else {
        output(json!({"error":"invalid_arguments"}));
        return EXIT_USAGE;
    };
    if !positionals.is_empty() {
        output(json!({"error":"invalid_arguments"}));
        return EXIT_USAGE;
    }
    let scopes = match flags.get("access").map(String::as_str) {
        None => None,
        Some("read") => Some(json!(["read_targets"])),
        Some("chat") => Some(json!(["read_targets", "write_sessions"])),
        Some("chat,interactions") => Some(json!([
            "read_targets",
            "write_sessions",
            "control_interactions"
        ])),
        Some("chat,stop") => Some(json!(["read_targets", "write_sessions", "control_stop"])),
        Some("chat,interactions,stop" | "chat,stop,interactions") => Some(json!([
            "read_targets",
            "write_sessions",
            "control_interactions",
            "control_stop"
        ])),
        _ => {
            output(json!({"error":"invalid_arguments"}));
            return EXIT_USAGE;
        }
    };
    let Some(server) = flags.get("server") else {
        output(json!({"error":"missing_server"}));
        return EXIT_USAGE;
    };
    let name = flags
        .get("profile")
        .cloned()
        .unwrap_or_else(|| "default".into());
    if profile::validate_name(&name).is_err() {
        output(json!({"error":"invalid_profile_name"}));
        return EXIT_USAGE;
    }
    let profile_path = flags
        .get("profile-file")
        .map(PathBuf::from)
        .unwrap_or_else(profile::default_path);
    if profile::validate_destination(&profile_path).is_err() {
        output(json!({"error":"profile_path_unsafe"}));
        return EXIT_USAGE;
    }
    let ca = flags.get("ca-cert").cloned();
    if profile::validate_server(server).is_err() {
        output(json!({"error":"https_origin_required"}));
        return EXIT_USAGE;
    }
    let bootstrap = profile::Profile {
        server: server.clone(),
        token: "bootstrap".into(),
        ca_cert: ca.clone(),
    };
    let Ok(http) = client(&bootstrap, None) else {
        output(json!({"error":"client_init_failed"}));
        return EXIT_NETWORK;
    };
    let origin = server.trim_end_matches('/');
    let mut request = json!({"client_name":name});
    if let Some(scopes) = scopes {
        request["scopes"] = scopes;
    }
    let response = match http
        .post(format!("{origin}/api/device/flow"))
        .json(&request)
        .send()
        .await
    {
        Ok(response) => response,
        Err(_) => {
            output(json!({"error":"network"}));
            return EXIT_NETWORK;
        }
    };
    if !response.status().is_success() {
        output(json!({"error":"device_start_failed","status":response.status().as_u16()}));
        return EXIT_DEVICE;
    }
    let start: Value = response.json().await.unwrap_or_default();
    let Some(code) = start["device_code"]
        .as_str()
        .filter(|value| !value.is_empty())
    else {
        output(json!({"error":"invalid_response"}));
        return EXIT_DEVICE;
    };
    let Some(expires_at) = start["expires_at"]
        .as_u64()
        .filter(|value| *value > now_secs())
    else {
        output(json!({"error":"invalid_response"}));
        return EXIT_DEVICE;
    };
    let Some(user_code) = start["user_code"]
        .as_str()
        .filter(|value| !value.is_empty())
    else {
        output(json!({"error":"invalid_response"}));
        return EXIT_DEVICE;
    };
    let interval = start["interval"].as_u64().unwrap_or(2).clamp(1, 60);
    let remaining = expires_at.saturating_sub(now_secs()).min(3600);
    output(
        json!({"status":"pending","user_code":user_code,"verification_uri":start["verification_uri"],"expires_at":expires_at}),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(remaining);
    loop {
        if std::time::Instant::now() >= deadline {
            output(json!({"status":"expired"}));
            return EXIT_DEVICE;
        }
        tokio::time::sleep(Duration::from_secs(interval)).await;
        let response = match http
            .post(format!("{origin}/api/device/flow/poll"))
            .json(&json!({"device_code":code}))
            .send()
            .await
        {
            Ok(response) => response,
            Err(_) => {
                output(json!({"error":"network"}));
                return EXIT_NETWORK;
            }
        };
        let status = response.status();
        let body: Value = response.json().await.unwrap_or_default();
        if status == StatusCode::TOO_MANY_REQUESTS {
            output(body);
            return EXIT_DEVICE;
        }
        if !status.is_success() {
            output(body);
            return if status == StatusCode::UNAUTHORIZED {
                EXIT_AUTH
            } else {
                EXIT_DEVICE
            };
        }
        match body["status"].as_str() {
            Some("pending") => continue,
            Some("authorized") => {
                let Some(token) = body["secret"].as_str().filter(|value| !value.is_empty()) else {
                    output(json!({"error":"invalid_authorization"}));
                    return EXIT_AUTH;
                };
                let saved = profile::Profile {
                    server: server.clone(),
                    token: token.to_owned(),
                    ca_cert: ca,
                };
                if profile::save_atomic(&profile_path, &name, &saved).is_err() {
                    output(json!({"error":"profile_write_failed"}));
                    return EXIT_AUTH;
                }
                output(json!({"status":"authorized","profile":name}));
                return EXIT_OK;
            }
            Some(status) => {
                output(json!({"status":status}));
                return EXIT_DEVICE;
            }
            None => {
                output(json!({"error":"invalid_response"}));
                return EXIT_DEVICE;
            }
        }
    }
}

async fn query_command(args: &[String]) -> i32 {
    query::run(args).await
}

#[tokio::main]
async fn main() {
    let Ok(args) = std::env::args_os()
        .skip(1)
        .map(std::ffi::OsString::into_string)
        .collect::<Result<Vec<_>, _>>()
    else {
        // std::env::args would panic and print untrusted argument bytes.
        output(json!({"error":"invalid_arguments"}));
        std::process::exit(EXIT_USAGE);
    };
    let code = match args.first().map(String::as_str) {
        Some("device") if args.get(1).map(String::as_str) == Some("login") => {
            device_login(&args[2..]).await
        }
        Some("github") if args.get(1).map(String::as_str) == Some("issue") => {
            github::issue(&args[2..]).await
        }
        Some("github") if args.get(1).map(String::as_str) == Some("ticket") => {
            github::ticket(&args[2..]).await
        }
        Some("query") => query_command(&args[1..]).await,
        Some("recovery") => recovery::run(&args[1..]).await,
        Some("interaction") => interaction::run(&args[1..]).await,
        Some("stop") => stop::run(&args[1..]).await,
        Some("chat") => submit::run(&args[1..]).await,
        _ => {
            output(json!({"error":"usage"}));
            EXIT_USAGE
        }
    };
    std::process::exit(code);
}
