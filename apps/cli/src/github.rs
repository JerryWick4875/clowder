//! Local, read-only GitHub queries using the user's configured gh.
use crate::{
    EXIT_AUTH, EXIT_DEVICE, EXIT_NETWORK, EXIT_OK, EXIT_USAGE, args::parse_args, query::emit,
};
use clowder_github::{project, valid_repo};
use serde_json::{Value, json};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::time::timeout;

const MAX_BYTES: u64 = 512 * 1024;
const GH_TIMEOUT: Duration = Duration::from_secs(5);
const GH_FAILED: (i32, &str) = (EXIT_DEVICE, "gh_failed");

async fn get(
    repo: &str,
    number: u64,
    suffix: &str,
    filter: &str,
) -> Result<Value, (i32, &'static str)> {
    let mut child = Command::new("gh")
        .args(["api", "--hostname", "github.com", "--method", "GET"])
        .arg(format!("repos/{repo}/issues/{number}{suffix}"))
        .args(["--jq", filter])
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env_remove("GH_DEBUG")
        .env_remove("GH_FORCE_TTY")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| (EXIT_USAGE, "gh_unavailable"))?;

    let data = read_gh(&mut child, GH_TIMEOUT).await?;
    serde_json::from_slice(&data).map_err(|_| (EXIT_DEVICE, "invalid_response"))
}

async fn get_issue(repo: &str, number: u64) -> Result<Value, (i32, &'static str)> {
    let body = get(repo, number, "", "del(.body, .body_text, .body_html)").await?;
    project(&body, repo, number).map_err(|error| (EXIT_DEVICE, error))
}

async fn read_gh(child: &mut Child, limit: Duration) -> Result<Vec<u8>, (i32, &'static str)> {
    // Bound the pipe and process lifetime together. EOF can precede exit.
    let mut data = Vec::new();
    let result = timeout(limit, async {
        let stdout = child.stdout.take().ok_or(GH_FAILED)?;
        let bytes = stdout
            .take(MAX_BYTES + 1)
            .read_to_end(&mut data)
            .await
            .map_err(|_| GH_FAILED)?;
        if bytes as u64 > MAX_BYTES {
            return Err((EXIT_DEVICE, "response_too_large"));
        }
        match child.wait().await.map_err(|_| GH_FAILED)?.code() {
            Some(0) => Ok(data),
            Some(4) => Err((EXIT_AUTH, "unauthenticated")),
            _ => Err(GH_FAILED),
        }
    })
    .await
    .unwrap_or(Err((EXIT_NETWORK, "gh_timeout")));
    if child.id().is_some() {
        child.kill().await.map_err(|_| GH_FAILED)?;
    }
    result
}

fn target(args: &[String]) -> Result<(String, u64), &'static str> {
    let (positional, mut flags) = parse_args(args, &["repo", "number"])?;
    if !positional.is_empty() {
        return Err("invalid_arguments");
    }
    let repo = flags.remove("repo").ok_or("missing_repo")?;
    if !valid_repo(&repo) {
        return Err("invalid_repo");
    }
    let raw = flags.get("number").ok_or("missing_number")?;
    let number = raw
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0 && raw.bytes().all(|c| c.is_ascii_digit()))
        .ok_or("invalid_number")?;
    Ok((repo, number))
}

pub async fn issue(args: &[String]) -> i32 {
    run(args, false).await
}

pub async fn ticket(args: &[String]) -> i32 {
    run(args, true).await
}

async fn run(args: &[String], with_context: bool) -> i32 {
    let result = match target(args) {
        Ok((repo, number)) if with_context => match get(&repo, number, "", ".").await {
            Ok(root) => {
                let repo = &repo;
                clowder_github::read(repo, number, &root, |id, path| async move {
                    let filter = if path.is_empty() {
                        "del(.body, .body_text, .body_html)"
                    } else {
                        "."
                    };
                    get(repo, id, path, filter).await.ok()
                })
                .await
                .map(|(ticket, _)| ticket)
                .map_err(|e| (EXIT_DEVICE, e))
            }
            Err(error) => Err(error),
        },
        Ok((repo, number)) => get_issue(&repo, number).await,
        Err(error) => Err((EXIT_USAGE, error)),
    };
    match result {
        Ok(body) => {
            emit(&body, None);
            EXIT_OK
        }
        Err((code, error)) => {
            emit(&json!({"error":error}), None);
            code
        }
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn times_out_and_reaps_gh_when_stdout_closes_before_exit() {
    let mut child = Command::new("/bin/sh")
        .args(["-c", "exec 1>&-; exec /bin/sleep 8"])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pipe = child.stdout.as_mut().unwrap();
    assert_eq!(pipe.read(&mut [0]).await.unwrap(), 0);
    let result = read_gh(&mut child, Duration::from_millis(10)).await;
    assert_eq!(result, Err((3, "gh_timeout")));
    assert!(child.id().is_none(), "child not reaped");
}
