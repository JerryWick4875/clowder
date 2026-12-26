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
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}
