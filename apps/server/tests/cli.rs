use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_clowder-server");

#[test]
fn no_arguments_and_help_describe_the_server() {
    for args in [&[][..], &["--help"]] {
        let output = Command::new(BIN).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(0));
        assert!(output.stderr.is_empty());
        let help = String::from_utf8(output.stdout).unwrap();
        assert!(help.contains("clowder-server"));
        assert!(help.contains("中心服务"));
        assert!(help.contains("--help"));
        assert!(help.contains("--version"));
    }
}

#[test]
fn version_identifies_the_server_and_protocol() {
    let output = Command::new(BIN).arg("--version").output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stderr.is_empty());
    let expected = format!("clowder-server {} (protocol 1)", env!("CARGO_PKG_VERSION"));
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
fn subcommand_help_documents_options_and_environment_variables() {
    let init = Command::new(BIN).args(["init", "--help"]).output().unwrap();
    assert_eq!(init.status.code(), Some(0));
    assert!(init.stderr.is_empty());
    let init_help = String::from_utf8(init.stdout).unwrap();
    for expected in ["--database", "--username", "CLOWDER_DATABASE", "密码"] {
        assert!(
            init_help.contains(expected),
            "init help missing {expected}: {init_help}"
        );
    }

    let serve = Command::new(BIN)
        .args(["serve", "--help"])
        .output()
        .unwrap();
    assert_eq!(serve.status.code(), Some(0));
    assert!(serve.stderr.is_empty());
    let serve_help = String::from_utf8(serve.stdout).unwrap();
    let schema_version = format!("schema v{}", clowder_server::db::SCHEMA_VERSION);
    for expected in [
        "--database",
        "--bind",
        "--port",
        "--cert",
        "--key",
        "--web-dir",
        "--ticket-trial",
        "--session-ttl-secs",
        "--pairing-ttl-secs",
        "CLOWDER_DATABASE",
        "CLOWDER_BIND",
        "CLOWDER_PORT",
        "CLOWDER_TLS_CERT",
        "CLOWDER_TLS_KEY",
        "CLOWDER_WEB_DIR",
        "CLOWDER_SESSION_TTL_SECS",
        "CLOWDER_PAIRING_TTL_SECS",
        schema_version.as_str(),
    ] {
        assert!(
            serve_help.contains(expected),
            "serve help missing {expected}: {serve_help}"
        );
    }
    assert!(
        !serve_help.contains("schema v4"),
        "serve help should not mention stale schema v4: {serve_help}"
    );
}

#[test]
fn ticket_trial_requires_an_explicit_database_and_https_only() {
    use clowder_server::cli::{Command, parse};
    let serve = |options: &[&str]| {
        let Command::Serve(args) = parse(
            ["serve", "--ticket-trial", "--cert", "crt", "--key", "key"]
                .into_iter()
                .chain(options.iter().copied())
                .map(Into::into),
        )
        .unwrap() else {
            panic!()
        };
        args.resolve()
    };
    assert!(serve(&["--database", "new.db"]).is_ok());
    assert!(serve(&[]).is_err());
    assert!(serve(&["--database", "db", "--http", "--https-port", "8443"]).is_err());
}
