#![cfg(unix)]

use serde_json::{Value, json};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

const ARGS: [&str; 4] = ["--repo", "Cat-Lab/cli.test", "--number", "42"];

fn issue() -> Value {
    json!({
        "url":"https://api.github.com/repos/cat-lab/cli.test/issues/42",
        "repository_url":"https://api.github.com/repos/cat-lab/cli.test",
        "html_url":"https://github.com/cat-lab/cli.test/issues/42",
        "number":42, "state":"open", "title":"检查 CLI",
        "labels":[{"name":"type:ticket","color":"fff"}],
        "assignees":[{"login":"alice","id":1},{"login":"bob","id":2}],
        "body":"unrelated content"
    })
}

fn fake_gh(dir: &Path, script: &str) {
    let path = dir.join("gh");
    fs::write(&path, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn cli(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_clowder-cli"));
    command
        .env_clear()
        .env("PATH", dir)
        .current_dir(dir)
        .args(["github", "issue"])
        .args(args);
    command
}

fn check(command: &mut Command, code: i32, expected: Value) {
    let out = command.output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    assert!(out.stderr.is_empty());
    assert_eq!(out.stdout, format!("{expected}\n").as_bytes());
}

#[test]
fn reads_one_issue_with_an_explicit_non_interactive_get_and_no_profile() {
    let dir = tempdir().unwrap();
    fake_gh(
        dir.path(),
        r#"
        [ "$GH_PROMPT_DISABLED" = 1 ]
        printf '%s\n' "$@" >> calls
        echo 'unrelated diagnostic' >&2
        printf '%s' "$RESPONSE"
    "#,
    );
    check(
        cli(dir.path(), &ARGS).env("RESPONSE", issue().to_string()),
        0,
        json!({
            "repo":"Cat-Lab/cli.test","number":42,"state":"open","title":"检查 CLI",
            "labels":["type:ticket"],"assignees":["alice","bob"]
        }),
    );
    let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
    let args: Vec<_> = calls.lines().collect();
    assert_eq!(args.len(), 8);
    assert_eq!(
        args[..7],
        [
            "api",
            "--hostname",
            "github.com",
            "--method",
            "GET",
            "repos/Cat-Lab/cli.test/issues/42",
            "--jq"
        ]
    );
}

fn reject(command: &mut Command, code: i32, error: &str) {
    check(command, code, json!({"error":error}));
}

#[test]
fn rejects_invalid_targets_and_extra_flags_before_running_gh() {
    let dir = tempdir().unwrap();
    fake_gh(dir.path(), "echo called >> calls");
    for repo in [
        "owner",
        "/repo",
        "-owner/repo",
        "o/r/s",
        "o/..",
        "o/%2e%2e",
        "o/r?x",
        "{owner}/r",
        "o/r;echo",
        "o/",
        "o/.",
        "o/clw_token_placeholder",
        &format!("o/{}", "r".repeat(101)),
    ] {
        reject(
            &mut cli(dir.path(), &["--repo", repo, "--number", "1"]),
            2,
            "invalid_repo",
        );
    }
    for number in ["0", "-1", "+1", "1x", "18446744073709551616"] {
        reject(
            &mut cli(dir.path(), &["--repo", "a/b", "--number", number]),
            2,
            "invalid_number",
        );
    }
    for extra in [&["--repo", "a/b"][..], &["--profile", "work"], &["extra"]] {
        reject(cli(dir.path(), &ARGS).args(extra), 2, "invalid_arguments");
    }
    reject(&mut cli(dir.path(), &ARGS[..2]), 2, "missing_number");
    reject(&mut cli(dir.path(), &ARGS[2..]), 2, "missing_repo");

    let invalid = std::ffi::OsStr::from_bytes(b"owner/\xff");
    reject(
        cli(dir.path(), &["--number", "1", "--repo"]).arg(invalid),
        2,
        "invalid_arguments",
    );
    assert!(!dir.path().join("calls").exists());
}

#[test]
fn rejects_a_pull_request_or_a_mismatched_or_malformed_issue() {
    let dir = tempdir().unwrap();
    fake_gh(dir.path(), r#"printf '%s' "$RESPONSE""#);
    for (field, value) in [
        ("number", json!(43)),
        (
            "repository_url",
            json!("https://api.github.com/repos/cat-lab/other"),
        ),
        (
            "url",
            json!("https://api.github.com/repos/cat-lab/cli.test/issues/43"),
        ),
        (
            "html_url",
            json!("https://example.com/cat-lab/cli.test/issues/42"),
        ),
        (
            "html_url",
            json!("https://github.com/cat-lab/cli.test/pull/42"),
        ),
        ("state", json!("unknown")),
        ("title", json!(null)),
        ("title", json!("someone pasted clw_token_placeholder")),
        ("labels", json!([{"name":"github_pat_placeholder"}])),
        ("labels", json!([{"name": {"unexpected":"content"}}])),
        ("assignees", json!([{"login":""}])),
    ] {
        let mut body = issue();
        body[field] = value;
        reject(
            cli(dir.path(), &ARGS).env("RESPONSE", body.to_string()),
            5,
            "invalid_response",
        );
    }
    let mut pr = issue();
    pr["pull_request"] = json!({});
    pr["html_url"] = json!("https://github.com/cat-lab/cli.test/pull/42");
    reject(
        cli(dir.path(), &ARGS).env("RESPONSE", pr.to_string()),
        5,
        "not_an_issue",
    );
    reject(
        cli(dir.path(), &ARGS).env("RESPONSE", "not json"),
        5,
        "invalid_response",
    );
}

#[test]
fn reports_missing_or_failed_gh_without_echoing_its_output() {
    let dir = tempdir().unwrap();
    reject(&mut cli(dir.path(), &ARGS), 2, "gh_unavailable");
    fake_gh(
        dir.path(),
        r#"
        echo "private diagnostic" >&2
        printf '%s' "$RESPONSE"
        exit "$EXIT"
    "#,
    );
    reject(
        cli(dir.path(), &ARGS)
            .env("RESPONSE", issue().to_string())
            .env("EXIT", "1"),
        5,
        "gh_failed",
    );
    reject(
        cli(dir.path(), &ARGS)
            .env("RESPONSE", "private")
            .env("EXIT", "4"),
        4,
        "unauthenticated",
    );
}

#[test]
fn stops_gh_when_its_output_exceeds_the_limit() {
    let dir = tempdir().unwrap();
    fake_gh(dir.path(), r#"printf '%524289s' x"#);
    reject(&mut cli(dir.path(), &ARGS), 5, "response_too_large");
}
