use std::net::TcpListener;
use std::process::Command;
use std::process::Stdio;
use std::thread;
use std::time::Duration;

use clowder_cli::profile::{Profile, save_atomic};
use serde_json::Value;
use tempfile::tempdir;

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_clowder-cli"))
}

#[test]
fn device_login_rejects_unreadable_ca_before_network() {
    let dir = tempdir().unwrap();
    let profile_file = dir.path().join("profiles.json");
    let output = cli()
        .args([
            "device",
            "login",
            "--server",
            "https://example.test",
            "--profile",
            "work",
            "--profile-file",
            profile_file.to_str().unwrap(),
            "--ca-cert",
            dir.path().join("missing.pem").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["error"], "client_init_failed");
}

#[test]
fn target_check_requires_positive_generation_with_json_usage_error() {
    let dir = tempdir().unwrap();
    let profile_file = dir.path().join("profiles.json");
    save_atomic(
        &profile_file,
        "work",
        &Profile {
            server: "https://example.test".into(),
            token: "clw_token_test".into(),
            ca_cert: None,
        },
    )
    .unwrap();
    let output = cli()
        .args([
            "query",
            "target-check",
            "--profile",
            "work",
            "--profile-file",
            profile_file.to_str().unwrap(),
            "--environment",
            "env",
            "--instance",
            "main",
            "--directory",
            "/workspace",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["error"], "invalid_generation");
}

#[test]
fn query_ca_cert_accepts_trusted_ca_and_rejects_wrong_ca_over_real_tls() {
    let dir = tempdir().unwrap();
    let ca_key = dir.path().join("ca.key");
    let ca_pem = dir.path().join("ca.pem");
    let unrelated_ca_key = dir.path().join("unrelated-ca.key");
    let unrelated_ca_pem = dir.path().join("unrelated-ca.pem");
    let server_key = dir.path().join("server.key");
    let server_csr = dir.path().join("server.csr");
    let server_pem = dir.path().join("server.pem");
    let ca_config = dir.path().join("ca.cnf");
    let server_config = dir.path().join("server.cnf");
    std::fs::write(
        &ca_config,
        "[req]\ndistinguished_name=req_distinguished_name\nx509_extensions=v3_ca\nprompt=no\n[req_distinguished_name]\n[v3_ca]\nbasicConstraints=critical,CA:true,pathlen:1\nkeyUsage=critical,keyCertSign,cRLSign\n",
    )
    .unwrap();
    std::fs::write(
        &server_config,
        "[req]\ndistinguished_name=req_distinguished_name\nprompt=no\n[req_distinguished_name]\nCN=localhost\n[v3_server]\nsubjectAltName=DNS:localhost\nbasicConstraints=critical,CA:false\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n",
    )
    .unwrap();
    let openssl = |args: &[&str]| {
        let output = Command::new("openssl").args(args).output().unwrap();
        assert!(
            output.status.success(),
            "openssl failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    for (subject, key, pem) in [
        ("/CN=CLI test CA", &ca_key, &ca_pem),
        (
            "/CN=Unrelated CLI test CA",
            &unrelated_ca_key,
            &unrelated_ca_pem,
        ),
    ] {
        openssl(&[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-config",
            ca_config.to_str().unwrap(),
            "-subj",
            subject,
            "-keyout",
            key.to_str().unwrap(),
            "-out",
            pem.to_str().unwrap(),
        ]);
    }
    openssl(&[
        "req",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-config",
        server_config.to_str().unwrap(),
        "-keyout",
        server_key.to_str().unwrap(),
        "-out",
        server_csr.to_str().unwrap(),
    ]);
    openssl(&[
        "x509",
        "-req",
        "-in",
        server_csr.to_str().unwrap(),
        "-CA",
        ca_pem.to_str().unwrap(),
        "-CAkey",
        ca_key.to_str().unwrap(),
        "-CAcreateserial",
        "-days",
        "1",
        "-extfile",
        server_config.to_str().unwrap(),
        "-extensions",
        "v3_server",
        "-out",
        server_pem.to_str().unwrap(),
    ]);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut server = Command::new("openssl")
        .args([
            "s_server",
            "-accept",
            &port.to_string(),
            "-cert",
            server_pem.to_str().unwrap(),
            "-key",
            server_key.to_str().unwrap(),
            "-www",
            "-quiet",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(300));
    let profile_file = dir.path().join("profiles.json");
    save_atomic(
        &profile_file,
        "work",
        &Profile {
            server: format!("https://localhost:{port}"),
            token: "clw_token_test".into(),
            ca_cert: None,
        },
    )
    .unwrap();
    let trusted = cli()
        .args([
            "query",
            "--profile",
            "work",
            "--profile-file",
            profile_file.to_str().unwrap(),
            "--ca-cert",
            ca_pem.to_str().unwrap(),
            "environments",
        ])
        .output()
        .unwrap();
    let rejected = cli()
        .args([
            "query",
            "environments",
            "--profile",
            "work",
            "--profile-file",
            profile_file.to_str().unwrap(),
            "--ca-cert",
            unrelated_ca_pem.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    server.kill().unwrap();
    let _ = server.wait();

    assert_eq!(trusted.status.code(), Some(5));
    assert_eq!(
        serde_json::from_slice::<Value>(&trusted.stdout).unwrap()["error"],
        "invalid_response"
    );
    assert_eq!(rejected.status.code(), Some(3));
    let body: Value = serde_json::from_slice(&rejected.stdout).unwrap();
    assert_eq!(body["error"], "network");
}

#[test]
fn query_rejects_extra_positionals_and_environment_path_injection() {
    let dir = tempdir().unwrap();
    let profile_file = dir.path().join("profiles.json");
    save_atomic(
        &profile_file,
        "work",
        &Profile {
            server: "https://example.test".into(),
            token: "clw_token_test".into(),
            ca_cert: None,
        },
    )
    .unwrap();

    let extra = cli()
        .args([
            "query",
            "environments",
            "unexpected",
            "--profile",
            "work",
            "--profile-file",
            profile_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(extra.status.code(), Some(2));
    assert_eq!(
        serde_json::from_slice::<Value>(&extra.stdout).unwrap()["error"],
        "invalid_arguments"
    );

    let traversal = cli()
        .args([
            "query",
            "instances",
            "--profile",
            "work",
            "--profile-file",
            profile_file.to_str().unwrap(),
            "--environment",
            "env/../escape",
        ])
        .output()
        .unwrap();
    assert_eq!(traversal.status.code(), Some(2));
    assert_eq!(
        serde_json::from_slice::<Value>(&traversal.stdout).unwrap()["error"],
        "invalid_environment"
    );
}

#[cfg(unix)]
#[test]
fn query_reports_profile_permission_error_without_collapsing_to_not_found() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let profile_file = dir.path().join("profiles.json");
    save_atomic(
        &profile_file,
        "work",
        &Profile {
            server: "https://example.test".into(),
            token: "clw_token_test".into(),
            ca_cert: None,
        },
    )
    .unwrap();
    std::fs::set_permissions(&profile_file, std::fs::Permissions::from_mode(0o644)).unwrap();

    let output = cli()
        .args([
            "query",
            "environments",
            "--profile",
            "work",
            "--profile-file",
            profile_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["error"],
        "profile_permissions_invalid"
    );
}
