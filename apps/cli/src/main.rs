use clowder_cli::{EXIT_AUTH, EXIT_DEVICE, EXIT_NETWORK, EXIT_OK, EXIT_USAGE, profile};
use reqwest::{Certificate, Client, Method, RequestBuilder, StatusCode};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn output(value: Value) {
    println!(
        "{}",
        serde_json::to_string(&value).unwrap_or_else(|_| "{\"error\":\"serialization\"}".into())
    );
}

fn parse_args(
    args: &[String],
    allowed: &[&str],
) -> Result<(Vec<String>, BTreeMap<String, String>), String> {
    let mut positionals = Vec::new();
    let mut flags = BTreeMap::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if let Some(name) = arg.strip_prefix("--") {
            if !allowed.contains(&name) || flags.contains_key(name) {
                return Err("invalid_arguments".into());
            }
            let value = args
                .get(index + 1)
                .filter(|value| !value.starts_with("--"))
                .ok_or_else(|| "missing_option_value".to_owned())?;
            flags.insert(name.to_owned(), value.clone());
            index += 2;
        } else {
            positionals.push(arg.clone());
            index += 1;
        }
    }
    Ok((positionals, flags))
}

fn strict_environment_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn client(profile: &profile::Profile, ca_override: Option<&str>) -> Result<Client, String> {
    profile::validate_server(&profile.server)?;
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15));
    if let Some(path) = ca_override.or(profile.ca_cert.as_deref()) {
        let bytes = std::fs::read(path).map_err(|_| "ca_cert_unreadable")?;
        builder = builder
            .add_root_certificate(Certificate::from_pem(&bytes).map_err(|_| "ca_cert_invalid")?);
    }
    builder.build().map_err(|_| "client_init_failed".into())
}

fn request(
    http: &Client,
    profile: &profile::Profile,
    method: Method,
    path: &str,
) -> RequestBuilder {
    http.request(
        method,
        format!("{}{}", profile.server.trim_end_matches('/'), path),
    )
    .bearer_auth(&profile.token)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn profile_error_code(error: &str) -> &'static str {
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

async fn device_login(args: &[String]) -> i32 {
    let Ok((positionals, flags)) =
        parse_args(args, &["server", "profile", "profile-file", "ca-cert"])
    else {
        output(json!({"error":"invalid_arguments"}));
        return EXIT_USAGE;
    };
    if !positionals.is_empty() {
        output(json!({"error":"invalid_arguments"}));
        return EXIT_USAGE;
    }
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
    let response = match http
        .post(format!("{origin}/api/device/flow"))
        .json(&json!({"client_name":name}))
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

async fn query(args: &[String]) -> i32 {
    let Ok((positionals, flags)) = parse_args(
        args,
        &[
            "profile",
            "profile-file",
            "ca-cert",
            "environment",
            "directory",
            "instance",
            "generation",
        ],
    ) else {
        output(json!({"error":"invalid_arguments"}));
        return EXIT_USAGE;
    };
    let Some(command) = positionals.first().map(String::as_str) else {
        output(json!({"error":"missing_query"}));
        return EXIT_USAGE;
    };
    if positionals.len() != 1 {
        output(json!({"error":"invalid_arguments"}));
        return EXIT_USAGE;
    }
    let Some(name) = flags.get("profile") else {
        output(json!({"error":"missing_profile"}));
        return EXIT_USAGE;
    };
    let path = flags
        .get("profile-file")
        .map(PathBuf::from)
        .unwrap_or_else(profile::default_path);
    let profile = match profile::load(&path, name) {
        Ok(profile) => profile,
        Err(error) => {
            output(json!({"error":profile_error_code(&error)}));
            return EXIT_AUTH;
        }
    };
    let Ok(http) = client(&profile, flags.get("ca-cert").map(String::as_str)) else {
        output(json!({"error":"client_init_failed"}));
        return EXIT_NETWORK;
    };
    let (method, route, body): (Method, String, Option<Value>) = match command {
        "environments" => (Method::GET, "/api/environments".into(), None),
        "instances" => {
            let Some(id) = flags
                .get("environment")
                .filter(|value| strict_environment_id(value))
            else {
                output(json!({"error":"invalid_environment"}));
                return EXIT_USAGE;
            };
            (
                Method::GET,
                format!("/api/environments/{id}/instances"),
                None,
            )
        }
        "sessions" => (Method::GET, "/api/sessions".into(), None),
        "target-check" => {
            let Some(id) = flags
                .get("environment")
                .filter(|value| strict_environment_id(value))
            else {
                output(json!({"error":"invalid_environment"}));
                return EXIT_USAGE;
            };
            let Some(dir) = flags.get("directory") else {
                output(json!({"error":"missing_directory"}));
                return EXIT_USAGE;
            };
            let Some(instance) = flags.get("instance") else {
                output(json!({"error":"missing_instance"}));
                return EXIT_USAGE;
            };
            let Some(generation) = flags
                .get("generation")
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|value| *value > 0)
            else {
                output(json!({"error":"invalid_generation"}));
                return EXIT_USAGE;
            };
            (
                Method::POST,
                format!("/api/environments/{id}/target/check"),
                Some(
                    json!({"directory":dir,"instance_id":instance,"connection_generation":generation}),
                ),
            )
        }
        _ => {
            output(json!({"error":"unknown_query"}));
            return EXIT_USAGE;
        }
    };
    let mut req = request(&http, &profile, method, &route);
    if let Some(body) = body {
        req = req.json(&body);
    }
    match req.send().await {
        Ok(response) => {
            let status = response.status();
            let body = response
                .json::<Value>()
                .await
                .unwrap_or_else(|_| json!({"error":"invalid_response"}));
            let invalid_response = body["error"] == "invalid_response";
            output(body);
            if status == StatusCode::UNAUTHORIZED {
                EXIT_AUTH
            } else if status.is_success() && !invalid_response {
                EXIT_OK
            } else {
                EXIT_DEVICE
            }
        }
        Err(_) => {
            output(json!({"error":"network"}));
            EXIT_NETWORK
        }
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("device") if args.get(1).map(String::as_str) == Some("login") => {
            device_login(&args[2..]).await
        }
        Some("query") => query(&args[1..]).await,
        _ => {
            output(json!({"error":"usage"}));
            EXIT_USAGE
        }
    };
    std::process::exit(code);
}
