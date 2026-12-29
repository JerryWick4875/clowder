use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_clowder-daemon");

#[test]
fn no_arguments_and_help_describe_the_daemon() {
    for args in [&[][..], &["--help"]] {
        let output = Command::new(BIN).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(0));
        assert!(output.stderr.is_empty());
        let help = String::from_utf8(output.stdout).unwrap();
        assert!(help.contains("clowder-daemon"));
        assert!(help.contains("守护进程"));
        assert!(help.contains("--help"));
        assert!(help.contains("--version"));
        assert!(help.contains("mcp-bridge"));
    }
}

#[test]
fn version_identifies_the_daemon_and_protocol() {
    let output = Command::new(BIN).arg("--version").output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stderr.is_empty());
    let expected = format!("clowder-daemon {} (protocol 1)", env!("CARGO_PKG_VERSION"));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim_end(),
        expected
    );
}

#[test]
fn invalid_arguments_fail_without_echoing_the_input() {
    for args in [
        &["unexpected"][..],
        &["--version", "unexpected"],
        &["--help", "unexpected"],
    ] {
        let output = Command::new(BIN).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains("--help"));
        assert!(!error.contains("unexpected"));
    }
}

#[cfg(unix)]
#[test]
fn invalid_utf8_arguments_fail_without_echoing_the_input() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let output = Command::new(BIN)
        .arg(OsStr::from_bytes(b"\xff"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.contains(&0xff));
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("--help"));
    assert!(!error.contains('\u{fffd}'));

    let generic = Command::new(BIN).arg("unexpected").output().unwrap();
    assert_eq!(error, String::from_utf8(generic.stderr).unwrap());
}

#[test]
fn cli_mcp_bridge_help_and_invalid_args() {
    // `mcp-bridge --help` exits 0 with usage and empty stderr.
    let help_out = Command::new(BIN)
        .args(["mcp-bridge", "--help"])
        .output()
        .unwrap();
    assert_eq!(help_out.status.code(), Some(0));
    assert!(help_out.stderr.is_empty());
    let help = String::from_utf8(help_out.stdout).unwrap();
    assert!(help.contains("mcp-bridge"));
    assert!(help.contains("--ipc-fd 3"));
    assert!(help.contains("--bootstrap-fd 4"));

    // Strict fixed FD 3/4 contract: all invalid forms exit 2 with zero echo.
    let invalid_cases: &[(&[&str], &str)] = &[
        (&["mcp-bridge"], "mcp-bridge"),
        (&["mcp-bridge", "--ipc-fd", "3"], "--ipc-fd"),
        (&["mcp-bridge", "--bootstrap-fd", "4"], "--bootstrap-fd"),
        (&["mcp-bridge", "--ipc-fd", "0", "--bootstrap-fd", "4"], "0"),
        (&["mcp-bridge", "--ipc-fd", "1", "--bootstrap-fd", "4"], "1"),
        (&["mcp-bridge", "--ipc-fd", "2", "--bootstrap-fd", "4"], "2"),
        (&["mcp-bridge", "--ipc-fd", "4", "--bootstrap-fd", "4"], "4"),
        (&["mcp-bridge", "--ipc-fd", "5", "--bootstrap-fd", "4"], "5"),
        (
            &["mcp-bridge", "--ipc-fd", "65", "--bootstrap-fd", "4"],
            "65",
        ),
        (&["mcp-bridge", "--ipc-fd", "3", "--bootstrap-fd", "0"], "0"),
        (&["mcp-bridge", "--ipc-fd", "3", "--bootstrap-fd", "1"], "1"),
        (&["mcp-bridge", "--ipc-fd", "3", "--bootstrap-fd", "2"], "2"),
        (&["mcp-bridge", "--ipc-fd", "3", "--bootstrap-fd", "3"], "3"),
        (&["mcp-bridge", "--ipc-fd", "3", "--bootstrap-fd", "5"], "5"),
        (
            &["mcp-bridge", "--ipc-fd", "3", "--bootstrap-fd", "65"],
            "65",
        ),
        (
            &["mcp-bridge", "--ipc-fd", "4", "--bootstrap-fd", "3"],
            "--ipc-fd",
        ),
        (&["mcp-bridge", "--ipc-fd=+3", "--bootstrap-fd=4"], "+3"),
        (&["mcp-bridge", "--ipc-fd=3", "--bootstrap-fd=+4"], "+4"),
        (&["mcp-bridge", "--ipc-fd=", "--bootstrap-fd=4"], "--ipc-fd"),
        (
            &[
                "mcp-bridge",
                "--ipc-fd",
                "secret_val",
                "--bootstrap-fd",
                "4",
            ],
            "secret_val",
        ),
        (
            &[
                "mcp-bridge",
                "--ipc-fd",
                "3",
                "--ipc-fd",
                "3",
                "--bootstrap-fd",
                "4",
            ],
            "--ipc-fd",
        ),
        (
            &[
                "mcp-bridge",
                "--ipc-fd",
                "3",
                "--bootstrap-fd",
                "4",
                "--bootstrap-fd",
                "4",
            ],
            "--bootstrap-fd",
        ),
        (
            &[
                "mcp-bridge",
                "--ipc-fd",
                "3",
                "--bootstrap-fd",
                "4",
                "--unknown-canary",
            ],
            "unknown-canary",
        ),
        (
            &[
                "mcp-bridge",
                "--ipc-fd",
                "3",
                "--bootstrap-fd",
                "4",
                "positional-canary",
            ],
            "positional-canary",
        ),
        (&["mcp-bridge", "--ipc-fd", "3", "--help"], "--ipc-fd"),
        (&["mcp-bridge", "--help", "--ipc-fd", "3"], "--ipc-fd"),
    ];

    for (args, forbidden_echo) in invalid_cases {
        let out = Command::new(BIN).args(*args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "expected exit 2 for {args:?}");
        assert!(out.stdout.is_empty(), "stdout must be empty for {args:?}");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(
            stderr.contains("--help"),
            "stderr must point to --help for {args:?}"
        );
        assert!(
            !stderr.contains(forbidden_echo),
            "stderr must not echo {forbidden_echo:?} for {args:?}: {stderr:?}"
        );
    }

    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let out = Command::new(BIN)
            .args([
                OsStr::new("mcp-bridge"),
                OsStr::new("--ipc-fd"),
                OsStr::from_bytes(b"\xffCANARY"),
                OsStr::new("--bootstrap-fd"),
                OsStr::new("4"),
            ])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        assert!(!out.stderr.contains(&0xff));
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(!stderr.contains("CANARY"));
    }
}

#[test]
fn check_db_refuses_writable_state_without_creating_chat_store() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("chat.sqlite");
    for args in [
        &["migrate-db", "--snapshot", "/chat.sqlite"][..],
        &[
            "migrate-db",
            "--snapshot",
            "/chat.sqlite",
            "--output",
            "relative",
        ],
        &["check-db"][..],
        &["check-db", "--snapshot", "chat.sqlite"],
        &[
            "check-db",
            "--snapshot",
            "/snapshot",
            "--before-first-connect",
        ],
    ] {
        let output = Command::new(BIN).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
    }
    let output = Command::new(BIN)
        .args(["check-db", "--snapshot"])
        .arg(&db)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(message.contains("未检查"));
    assert!(!message.contains(db.to_str().unwrap()));
    let output = Command::new(BIN)
        .args(["migrate-db", "--snapshot"])
        .arg(&db)
        .arg("--output")
        .arg(dir.path().join("new"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

#[cfg(target_os = "linux")]
mod instance_checks {
    use super::*;
    use serde_json::{Value, json};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::{Output, Stdio};

    fn check(dir: &Path, catalog: &Value, explain: bool) -> Output {
        let input = dir.join("instances.json");
        fs::write(&input, catalog.to_string()).unwrap();
        let mut command = Command::new(BIN);
        command.arg("check-instances");
        if explain {
            command.arg("--explain");
        }
        command
            .env_clear()
            .env("HOME", dir)
            .env("CLOWDER_DAEMON_STATE_DIR", dir.join("state"))
            .current_dir(dir)
            .stdin(Stdio::from(fs::File::open(input).unwrap()))
            .output()
            .unwrap()
    }

    #[test]
    fn explain_lists_local_instances_without_starting_tools_or_creating_state() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let binary = root.join("opencode");
        fs::write(&binary, "#!/bin/sh\ntouch launched\n").unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(root.join("opencode.json"), "private-marker").unwrap();
        let catalog = json!({"instances": [
            {"id":"work", "binary":binary, "root":root, "allowed_directories":[root],
             "system_account":clowder_daemon::targets::current_system_account().unwrap(),
             "config_sources":[{"kind":"opencode_project", "path":"opencode.json"}]},
            {"id":"personal", "binary":binary, "root":root, "allowed_directories":[root],
             "args":["private-marker"]}
        ]});
        let machine = check(root, &catalog, false);
        assert!(machine.status.success() && machine.stderr.is_empty());
        assert_eq!(machine.stdout, "实例配置通过\n".as_bytes());
        let report = check(root, &catalog, true);
        assert_eq!(report.status.code(), Some(0));
        assert!(report.stderr.is_empty());
        let text = String::from_utf8(report.stdout).unwrap();
        for item in [
            "work",
            "personal",
            "账号匹配",
            "当前账号",
            "授权目录 1 项通过",
            "connect",
            "未检查模型",
        ] {
            assert!(text.contains(item), "missing {item}");
        }
        assert!(!text.contains("private-marker") && !text.contains(root.to_str().unwrap()));
        assert_eq!(root.read_dir().unwrap().count(), 3);
    }

    #[test]
    fn explain_identifies_the_failed_field_without_echoing_the_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let binary = std::env::current_exe().unwrap();
        let missing = root.join("private-marker");
        let mut def = json!({"id":"private-marker", "root":root, "binary":binary, "allowed_directories":[root]});
        for (field, bad) in [
            ("system_account", json!("private-marker")),
            ("binary", json!(missing)),
            ("root", json!(missing)),
            ("allowed_directories", json!([root, missing])),
            ("allowed_git_metadata_roots", json!([missing])),
            (
                "config_sources",
                json!([{"kind":"opencode_project","path":"opencode.json"}]),
            ),
        ] {
            let mut invalid = def.clone();
            invalid[field] = bad;
            let result = check(root, &json!({"instances":[invalid]}), true);
            assert_eq!(result.status.code(), Some(1), "{field}");
            assert!(result.stdout.is_empty());
            let message = String::from_utf8(result.stderr).unwrap();
            assert!(
                message.contains(field) && message.contains("实例 1"),
                "{field}"
            );
            if field == "allowed_directories" {
                assert!(message.contains("第 2 项"));
            }
            assert!(
                !message.contains("private-marker") && !message.contains(root.to_str().unwrap())
            );
        }
        for (kind, required) in [
            ("opencode_project", "path"),
            ("credential_broker_loopback", "endpoint"),
        ] {
            let mut invalid = def.clone();
            invalid["config_sources"] = json!([
                {"kind":"credential_broker_loopback", "endpoint":"http://127.0.0.1:4567"},
                {"kind":kind}
            ]);
            let result = check(root, &json!({"instances":[invalid]}), true);
            assert_eq!(result.status.code(), Some(1));
            assert!(result.stdout.is_empty());
            let message = String::from_utf8(result.stderr).unwrap();
            assert!(message.contains("实例 1") && message.contains("config_sources 第 2 项"));
            assert!(message.contains(required));
            assert!(!message.contains("private-marker") && !message.contains("4567"));
        }
        def.as_object_mut().unwrap().remove("binary");
        for (catalog, expected) in [
            (json!({"instances":[def]}), "请补充 binary"),
            (json!({"private-marker":true}), "instances"),
            (json!({"instances":[]}), "至少"),
        ] {
            let result = check(root, &catalog, true);
            assert_eq!(result.status.code(), Some(1));
            assert!(result.stdout.is_empty());
            let message = String::from_utf8(result.stderr).unwrap();
            assert!(message.contains(expected) && !message.contains("private-marker"));
        }
    }

    #[test]
    fn only_preflight_requires_a_working_directory_and_writable_instance_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("runtime");
        fs::create_dir(&root).unwrap();
        let mut catalog = json!({"instances":[{"id":"work","binary":std::env::current_exe().unwrap(),"root":root}]});
        let verify = |catalog: &Value, field: &str| {
            let cold = check(dir.path(), catalog, false);
            assert!(cold.status.success());
            assert_eq!(cold.stdout, "实例配置通过\n".as_bytes());
            let preflight = check(dir.path(), catalog, true);
            assert_eq!(preflight.status.code(), Some(1));
            assert!(String::from_utf8(preflight.stderr).unwrap().contains(field));
        };
        verify(&catalog, "allowed_directories");
        if unsafe { libc::geteuid() } != 0 {
            catalog["instances"][0]["allowed_directories"] = json!([dir.path()]);
            fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
            verify(&catalog, "root");
        }
    }
}
