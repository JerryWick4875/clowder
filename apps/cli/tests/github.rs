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
    let mut command = github(dir, "issue");
    command.args(args);
    command
}

fn github(dir: &Path, subcommand: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_clowder-cli"));
    command
        .env_clear()
        .env("PATH", dir)
        .current_dir(dir)
        .args(["github", subcommand]);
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

fn ticket() -> Value {
    let mut root = issue();
    root["body"] = json!("## 验收标准\n- [ ] AC01 — 单行输出\n## 其他\nprivate");
    root["labels"] = json!([{"name":"type:ticket"},{"name":"ready-for-agent"}]);
    root["assignees"] = json!([]);
    root["comments"] = json!(0);
    root["issue_dependencies_summary"] = json!({"total_blocked_by":0,"blocked_by":0});
    root
}

fn context(root: &Value, comments: Value, blockers: Value) -> Value {
    let dir = tempdir().unwrap();
    fake_gh(
        dir.path(),
        r#"
        [ "$1 $2 $3 $4 $5" = "api --hostname github.com --method GET" ]
        case "$6" in
            repos/Cat-Lab/cli.test/issues/41) printf '%s' "$PARENT" ;;
            repos/Cat-Lab/cli.test/issues/40) printf '%s' "$DEP" ;;
            repos/Cat-Lab/cli.test/issues/42) printf '%s' "$ROOT" ;;
            repos/Cat-Lab/cli.test/issues/42/comments\?per_page=100) printf '%s' "$COMMENTS" ;;
            repos/Cat-Lab/cli.test/issues/42/dependencies/blocked_by\?per_page=100) printf '%s' "$BLOCKERS" ;;
            *) exit 1 ;;
        esac
    "#,
    );
    let out = github(dir.path(), "ticket")
        .args(ARGS)
        .env("ROOT", root.to_string())
        .env("PARENT", related(41, "type:spec").to_string())
        .env("DEP", related(40, "type:ticket").to_string())
        .env("COMMENTS", comments.to_string())
        .env("BLOCKERS", blockers.to_string())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(out.stderr.is_empty());
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!result.to_string().contains("private"));
    result
}

#[test]
fn standalone_ticket_only_reports_a_candidate_with_acceptance_data() {
    let result = context(&ticket(), json!([]), json!([]));
    assert_eq!(result["acceptance"], json!(["- [ ] AC01 — 单行输出"]));
    assert_eq!(result["candidate"], true);
    assert_eq!(result["reasons"], json!([]));
}

#[test]
fn incomplete_or_claimed_tickets_explain_why_they_cannot_start() {
    let claim = json!({"id":9, "issue_url":issue()["url"], "user":{"login":"bob"},
        "created_at":"2026-01-03T00:00:00Z",
        "body":"agent: private | branch: feat/42-cli | started: today\nprivate"});
    let mut root = ticket();
    root["comments"] = json!(1);
    let result = context(&root, json!([claim]), json!([]));
    assert_eq!(result["candidate"], false);
    assert_eq!(result["latest_claim"]["author"], "bob");
    assert_eq!(result["comments_complete"], true);
    assert_eq!(result["reasons"], json!(["claim_found"]));

    for (field, value, reason) in [
        ("state", json!("closed"), "closed"),
        (
            "labels",
            json!([{"name":"type:ticket"}]),
            "missing_ready_label",
        ),
        (
            "labels",
            json!([{"name":"ready-for-agent"}]),
            "missing_ticket_label",
        ),
        ("assignees", issue()["assignees"].clone(), "assigned"),
        ("body", json!(""), "missing_acceptance"),
        ("comments", json!(2), "comments_incomplete"),
    ] {
        let mut root = ticket();
        root[field] = value;
        let result = context(&root, json!([]), json!([]));
        assert_eq!(result["candidate"], false, "{reason}");
        assert_eq!(result["reasons"], json!([reason]));
    }
}

fn related(number: u64, kind: &str) -> Value {
    let mut data = issue();
    data["number"] = json!(number);
    data["labels"] = json!([{"name":kind}]);
    data["state"] = json!("closed");
    for key in ["url", "html_url"] {
        data[key] = json!(
            data[key]
                .as_str()
                .unwrap()
                .replace("/42", &format!("/{number}"))
        );
    }
    data
}

#[test]
fn native_relations_must_be_complete_and_consistent_with_the_ticket() {
    let parent = related(41, "type:spec");
    let blocker = related(40, "type:ticket");
    let mut root = ticket();
    root["parent_issue_url"] = parent["url"].clone();
    root["issue_dependencies_summary"]["total_blocked_by"] = json!(1);
    root["body"] = json!(
        "## 验收标准\n- [x] AC01 — 单行输出\n## 父 spec\n#41（对应 #41 AC01）\n## 依赖（Blocked by）\n#40。依据 #41。"
    );
    let result = context(&root, json!([]), json!([blocker]));
    assert_eq!(result["parent"]["number"], 41);
    assert_eq!(result["dependencies"][0]["state"], "closed");
    assert_eq!(result["dependencies_complete"], true);
    assert_eq!(result["candidate"], false);
    assert_eq!(result["reasons"], json!(["merge_unverified"]));
    let partial = context(&root, json!([]), json!([]));
    assert_eq!(partial["dependencies_complete"], false);
    assert_eq!(partial["candidate"], false);

    root["body"] = json!("Part of #39\nBlocked by: #38\n## 验收标准\n- [ ] AC01 — 结果");
    let conflict = context(&root, json!([]), json!([blocker]));
    for reason in ["parent_conflict", "dependency_conflict"] {
        assert!(
            conflict["reasons"]
                .as_array()
                .unwrap()
                .contains(&json!(reason))
        );
    }
}

#[test]
fn body_fallback_requires_verified_same_repository_issues() {
    for (declaration, reason) in [
        ("Part of #41。Blocked by: #40", "dependencies_incomplete"),
        (
            "## 依赖（Blocked by）\nNone。Blocked by: #40",
            "dependencies_incomplete",
        ),
        ("Blocked by: None。Part of #39", "parent_unverified"),
        ("## 补充\n说明。blocked  by：#40", "dependencies_incomplete"),
    ] {
        let mut root = ticket();
        root["parent_issue_url"] = related(41, "type:spec")["url"].clone();
        root["body"] = json!(format!("{declaration}\n## 验收标准\n- [ ] AC01 — 结果"));
        let result = context(&root, json!([]), json!([]));
        assert_eq!(result["candidate"], false, "{declaration}");
        assert_eq!(result["reasons"], json!([reason]));
    }
    for declaration in [
        "None（可立即开始）\n#40",
        "None（待确认）、#40",
        "None。前置为 #40",
        "#40（已关闭）、#39",
    ] {
        let mut root = ticket();
        root["body"] = json!(format!(
            "## 验收标准\n- [ ] AC01 — 结果\n## 依赖（Blocked by）\n{declaration}"
        ));
        let uncertain = context(&root, json!([]), json!([]));
        assert_eq!(uncertain["candidate"], false);
        assert_eq!(uncertain["dependencies_complete"], false);
    }
    let mut root = ticket();
    root["body"] = json!("Part of #41\nBlocked by: #40\n## 验收标准\n- [ ] AC01 — 结果");
    let result = context(&root, json!([]), json!([]));
    assert_eq!(result["parent"]["number"], 41);
    assert_eq!(
        result["dependencies"],
        json!([{"number":40,"state":"closed"}])
    );
    assert_eq!(result["candidate"], false);
    root["body"] = json!("Blocked by: #39\n## 验收标准\n- [ ] AC01 — 结果");
    let unknown = context(&root, json!([]), json!([]));
    assert_eq!(unknown["candidate"], false);
    assert_eq!(unknown["reasons"], json!(["dependencies_incomplete"]));
}
