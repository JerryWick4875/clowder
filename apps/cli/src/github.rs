//! Local, read-only GitHub queries using the user's configured gh.
use crate::{
    EXIT_AUTH, EXIT_DEVICE, EXIT_NETWORK, EXIT_OK, EXIT_USAGE, args::parse_args, query::emit,
};
use serde_json::{Value, json};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::time::timeout;

const MAX_BYTES: u64 = 512 * 1024;
const GH_TIMEOUT: Duration = Duration::from_secs(5);
const GH_FAILED: (i32, &str) = (EXIT_DEVICE, "gh_failed");

mod ticket;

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

// Reject recognizable secrets in public fields without reading either account's credentials.
fn contains_secret(value: &str) -> bool {
    [
        "clw_token_",
        "github_pat_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
    ]
    .iter()
    .any(|prefix| {
        value.match_indices(prefix).any(|(start, _)| {
            value.as_bytes()[start..].get(..16).is_some_and(|bytes| {
                bytes
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
            })
        })
    })
}

fn text(value: &Value) -> Result<&str, &'static str> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty() && !contains_secret(s))
        .ok_or("invalid_response")
}

fn names<'a>(list: &'a Value, key: &str) -> Result<Vec<&'a str>, &'static str> {
    list.as_array()
        .ok_or("invalid_response")?
        .iter()
        .map(|item| text(&item[key]))
        .collect()
}

fn project(body: &Value, repo: &str, number: u64) -> Result<Value, &'static str> {
    if body.get("pull_request").is_some() {
        return Err("not_an_issue");
    }
    // A moved repository or transferred issue may resolve at a different target.
    let api = format!("https://api.github.com/repos/{repo}");
    if body["number"].as_u64() != Some(number)
        || !text(&body["repository_url"])?.eq_ignore_ascii_case(&api)
        || !text(&body["url"])?.eq_ignore_ascii_case(&format!("{api}/issues/{number}"))
        || !text(&body["html_url"])?
            .eq_ignore_ascii_case(&format!("https://github.com/{repo}/issues/{number}"))
        || !matches!(body["state"].as_str(), Some("open" | "closed"))
    {
        return Err("invalid_response");
    }
    Ok(json!({
        "repo": repo, "number": number, "title": text(&body["title"])?, "state": body["state"],
        "labels": names(&body["labels"], "name")?, "assignees": names(&body["assignees"], "login")?,
    }))
}

fn valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    (1..=39).contains(&owner.len())
        && !owner.starts_with('-')
        && !owner.ends_with('-')
        && !owner.contains("--")
        && owner
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        && (1..=100).contains(&name.len())
        && !matches!(name, "." | "..")
        && !contains_secret(name)
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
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
        Ok((repo, number)) if with_context => ticket::read(&repo, number).await,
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
