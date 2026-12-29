mod common;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use common::*;

fn command_output(args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = std::process::Command::new(BIN);
    clean_env(&mut cmd);
    cmd.args(args);
    for (key, value) in envs {
        cmd.env(key, value);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .unwrap()
}

#[tokio::test]
async fn serve_requires_explicit_valid_certificate_with_actionable_error() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("clowder.db");
    let web = dir.path().join("web");
    write_web_fixture(&web);
    init_account(&db, "admin", "a valid password");
    let (_ca, server_cert) = generate_ca_and_server();
    let cert_path = dir.path().join("server.pem");
    let key_path = dir.path().join("server.key");
    write_file(&cert_path, &server_cert.cert_pem);
    write_file(&key_path, &server_cert.key_pem);

    let db_str = db.to_str().unwrap();
    let web_str = web.to_str().unwrap();

    let missing = command_output(
        &[
            "serve",
            "--database",
            db_str,
            "--port",
            "0",
            "--web-dir",
            web_str,
        ],
        &[],
    );
    assert_eq!(missing.status.code(), Some(2));
    assert!(missing.stdout.is_empty());
    let stderr = String::from_utf8(missing.stderr).unwrap();
    assert!(stderr.contains("--cert"), "stderr: {stderr}");
    assert!(stderr.contains("--key"), "stderr: {stderr}");
    assert!(stderr.contains("CLOWDER_TLS_CERT"), "stderr: {stderr}");
    assert!(stderr.contains("CLOWDER_TLS_KEY"), "stderr: {stderr}");
    assert!(!stderr.contains("listening on"));

    let cert_str = cert_path.to_str().unwrap();
    let key_str = key_path.to_str().unwrap();
    let missing_file = command_output(
        &[
            "serve",
            "--database",
            db_str,
            "--port",
            "0",
            "--web-dir",
            web_str,
            "--cert",
            cert_path.join("nope.pem").to_str().unwrap(),
            "--key",
            key_str,
        ],
        &[],
    );
    assert_ne!(missing_file.status.code(), Some(0));
    let stderr = String::from_utf8(missing_file.stderr).unwrap();
    assert!(stderr.contains("证书"), "stderr: {stderr}");
    assert!(
        stderr.contains("--cert") || stderr.contains("CLOWDER_TLS_CERT"),
        "stderr: {stderr}"
    );
    assert!(!stderr.contains("listening on"));

    let bad_cert = dir.path().join("bad.pem");
    write_file(&bad_cert, "not a certificate\n");
    let malformed = command_output(
        &[
            "serve",
            "--database",
            db_str,
            "--port",
            "0",
            "--web-dir",
            web_str,
            "--cert",
            bad_cert.to_str().unwrap(),
            "--key",
            key_str,
        ],
        &[],
    );
    assert_ne!(malformed.status.code(), Some(0));
    let stderr = String::from_utf8(malformed.stderr).unwrap();
    assert!(
        stderr.contains("证书") || stderr.contains("PEM"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("--cert") || stderr.contains("CLOWDER_TLS_CERT"),
        "stderr: {stderr}"
    );
    assert!(!stderr.contains("listening on"));

    // Certificate configured through environment variables still works.
    let env_started = TestServer::start(StartOptions {
        env: vec![
            ("CLOWDER_TLS_CERT".into(), cert_str.into()),
            ("CLOWDER_TLS_KEY".into(), key_str.into()),
        ],
        extra_args: vec!["--use-env-tls".into()],
        ..StartOptions::new(
            db.clone(),
            cert_path.clone(),
            key_path.clone(),
            web.clone(),
            String::new(),
        )
    });
    assert!(env_started.addr.ip().is_loopback());
}

#[tokio::test]
async fn serve_refuses_uninitialized_database_and_missing_web_build() {
    let dir = tempfile::tempdir().unwrap();
    let (_ca, server_cert) = generate_ca_and_server();
    let cert_path = dir.path().join("server.pem");
    let key_path = dir.path().join("server.key");
    write_file(&cert_path, &server_cert.cert_pem);
    write_file(&key_path, &server_cert.key_pem);
    let web = dir.path().join("web");
    write_web_fixture(&web);
    let cert_str = cert_path.to_str().unwrap();
    let key_str = key_path.to_str().unwrap();
    let web_str = web.to_str().unwrap();

    let missing_db = dir.path().join("missing.db");
    let output = command_output(
        &[
            "serve",
            "--database",
            missing_db.to_str().unwrap(),
            "--port",
            "0",
            "--cert",
            cert_str,
            "--key",
            key_str,
            "--web-dir",
            web_str,
        ],
        &[],
    );
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("尚未初始化"), "stderr: {stderr}");
    assert!(stderr.contains("clowder-server init"), "stderr: {stderr}");
    assert!(!missing_db.exists(), "serve must not create the database");

    let empty_db = dir.path().join("empty.db");
    std::fs::write(&empty_db, b"").unwrap();
    let output = command_output(
        &[
            "serve",
            "--database",
            empty_db.to_str().unwrap(),
            "--port",
            "0",
            "--cert",
            cert_str,
            "--key",
            key_str,
            "--web-dir",
            web_str,
        ],
        &[],
    );
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("尚未初始化"), "stderr: {stderr}");
    assert!(
        std::fs::read(&empty_db).unwrap().is_empty(),
        "serve must not create schema or modify an existing uninitialized database"
    );

    let db = dir.path().join("clowder.db");
    init_account(&db, "admin", "a valid password");
    let empty_web = dir.path().join("empty-web");
    std::fs::create_dir_all(&empty_web).unwrap();
    let output = command_output(
        &[
            "serve",
            "--database",
            db.to_str().unwrap(),
            "--port",
            "0",
            "--cert",
            cert_str,
            "--key",
            key_str,
            "--web-dir",
            empty_web.to_str().unwrap(),
        ],
        &[],
    );
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("Web"), "stderr: {stderr}");
    assert!(
        stderr.contains("npm run build") || stderr.contains("--web-dir"),
        "stderr: {stderr}"
    );
}

#[tokio::test]
async fn serve_defaults_to_loopback_and_explicit_0_0_0_0_accepts_lan_connections() {
    let dir = tempfile::tempdir().unwrap();
    let (ca, server_cert) = generate_ca_and_server();
    let cert = dir.path().join("server.pem");
    let key = dir.path().join("server.key");
    write_file(&cert, &server_cert.cert_pem);
    write_file(&key, &server_cert.key_pem);
    let web = dir.path().join("web");
    write_web_fixture(&web);
    let db = dir.path().join("clowder.db");
    init_account(&db, "admin", "a valid password");

    let loopback = TestServer::start(StartOptions::new(
        db.clone(),
        cert.clone(),
        key.clone(),
        web.clone(),
        ca.ca_pem.clone(),
    ));
    assert_eq!(loopback.addr.ip().to_string(), "127.0.0.1");
    let client = http_client(&ca.ca_pem);
    let response = client.get(loopback.url("/")).send().await.unwrap();
    assert_eq!(response.status(), 200);

    if let Some(lan_ip) = local_non_loopback_ip() {
        let target = SocketAddr::new(lan_ip, loopback.addr.port());
        assert!(
            TcpStream::connect_timeout(&target, Duration::from_millis(500)).is_err(),
            "default loopback server must not accept connections on {lan_ip}"
        );
    }

    let public = TestServer::start(StartOptions {
        bind: Some("0.0.0.0".to_owned()),
        ..StartOptions::new(
            db.clone(),
            cert.clone(),
            key.clone(),
            web.clone(),
            ca.ca_pem.clone(),
        )
    });
    assert_eq!(public.addr.ip().to_string(), "0.0.0.0");
    let loopback_via_public = format!("https://127.0.0.1:{}/", public.addr.port());
    let response = client.get(&loopback_via_public).send().await.unwrap();
    assert_eq!(response.status(), 200);
    if let Some(lan_ip) = local_non_loopback_ip() {
        let url = format!("https://{}:{}/", lan_ip, public.addr.port());
        let response = client.get(&url).send().await.unwrap();
        assert_eq!(
            response.status(),
            200,
            "LAN HTTPS request should succeed on 0.0.0.0 bind"
        );
    }

    // Plain HTTP must never be answered on the TLS listener.
    let mut stream = TcpStream::connect(public.addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let _ = stream.write_all(b"GET / HTTP/1.1\r\nHost: example\r\n\r\n");
    let mut buf = [0u8; 256];
    let read = stream.read(&mut buf).unwrap_or(0);
    let raw = String::from_utf8_lossy(&buf[..read]);
    assert!(
        !raw.starts_with("HTTP/"),
        "TLS port must not answer plaintext HTTP: {raw:?}"
    );
    assert!(
        !raw.contains("Clowder"),
        "TLS port leaked plaintext content: {raw:?}"
    );
}

#[tokio::test]
async fn serve_static_assets_and_security_headers_on_same_https_origin() {
    let dir = tempfile::tempdir().unwrap();
    let (ca, server_cert) = generate_ca_and_server();
    let cert = dir.path().join("server.pem");
    let key = dir.path().join("server.key");
    write_file(&cert, &server_cert.cert_pem);
    write_file(&key, &server_cert.key_pem);
    let web = dir.path().join("web");
    write_web_fixture(&web);
    write_file(&web.join("manifest.webmanifest"), "{}");
    write_file(&dir.path().join("secret.txt"), "OUTSIDE-WEB-SECRET");
    let db = dir.path().join("clowder.db");
    init_account(&db, "admin", "a valid password");

    let server = TestServer::start(StartOptions::new(db, cert, key, web, ca.ca_pem.clone()));
    let client = http_client(&ca.ca_pem);

    let index = client.get(server.url("/")).send().await.unwrap();
    assert_eq!(index.status(), 200);
    assert_eq!(
        index
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap(),
        "text/html; charset=utf-8"
    );
    let csp = index
        .headers()
        .get("content-security-policy")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(csp.contains("default-src 'self'"), "csp: {csp}");
    assert!(csp.contains("frame-ancestors 'none'"), "csp: {csp}");
    assert_eq!(
        index.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
    assert_eq!(index.headers().get("x-frame-options").unwrap(), "DENY");
    assert_eq!(
        index.headers().get("referrer-policy").unwrap(),
        "no-referrer"
    );
    assert!(index.headers().contains_key("strict-transport-security"));
    let index_length = index
        .headers()
        .get("content-length")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let html = index.text().await.unwrap();
    assert!(html.contains("Clowder fixture"));
    assert_eq!(index_length.parse::<usize>().unwrap(), html.len());

    let manifest = client
        .get(server.url("/manifest.webmanifest"))
        .send()
        .await
        .unwrap();
    assert_eq!(manifest.status(), 200);
    assert_eq!(
        manifest.headers()["content-type"],
        "application/manifest+json"
    );
    assert_eq!(manifest.headers()["cache-control"], "no-store");

    let head_index = client.head(server.url("/")).send().await.unwrap();
    assert_eq!(head_index.status(), 200);
    assert_eq!(
        head_index
            .headers()
            .get("content-length")
            .unwrap()
            .to_str()
            .unwrap(),
        index_length
    );
    assert_eq!(
        head_index
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap(),
        "text/html; charset=utf-8"
    );
    assert!(head_index.bytes().await.unwrap().is_empty());

    let asset = client
        .get(server.url("/assets/app.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(asset.status(), 200);
    assert!(
        asset
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/javascript")
    );
    let asset_length = asset
        .headers()
        .get("content-length")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let asset_body = asset.text().await.unwrap();
    assert!(asset_body.contains("clowder-asset"));
    assert_eq!(asset_length.parse::<usize>().unwrap(), asset_body.len());
    let head_asset = client
        .head(server.url("/assets/app.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(head_asset.status(), 200);
    assert_eq!(
        head_asset
            .headers()
            .get("content-length")
            .unwrap()
            .to_str()
            .unwrap(),
        asset_length
    );
    assert!(head_asset.bytes().await.unwrap().is_empty());

    for path in [
        "/assets/missing.js",
        "/%2e%2e/secret.txt",
        "/..%2fsecret.txt",
        "/assets/..%2f..%2fsecret.txt",
    ] {
        let response = client.get(server.url(path)).send().await.unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert!(
            !body.contains("OUTSIDE-WEB-SECRET"),
            "path traversal leaked via {path} ({status})"
        );
    }
    let missing = client
        .get(server.url("/assets/missing.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);

    // A client that trusts a different CA must fail certificate validation.
    let (other_ca, _) = generate_ca_and_server();
    let untrusted = http_client(&other_ca.ca_pem);
    assert!(untrusted.get(server.url("/")).send().await.is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn static_route_refuses_symlink_escape_outside_web_build() {
    let dir = tempfile::tempdir().unwrap();
    let (ca, server_cert) = generate_ca_and_server();
    let cert = dir.path().join("server.pem");
    let key = dir.path().join("server.key");
    write_file(&cert, &server_cert.cert_pem);
    write_file(&key, &server_cert.key_pem);
    let web = dir.path().join("web");
    write_web_fixture(&web);
    let secret = dir.path().join("secret.txt");
    write_file(&secret, "OUTSIDE-WEB-SECRET");
    std::os::unix::fs::symlink(&secret, web.join("leak.txt")).unwrap();
    let db = dir.path().join("clowder.db");
    init_account(&db, "admin", "a valid password");

    let server = TestServer::start(StartOptions::new(db, cert, key, web, ca.ca_pem.clone()));
    let client = http_client(&ca.ca_pem);
    let response = client.get(server.url("/leak.txt")).send().await.unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, 404, "symlink outside web dir must not be served");
    assert!(!body.contains("OUTSIDE-WEB-SECRET"));
}

#[test]
fn serve_rejects_private_files_or_aliases_inside_web_root_before_binding() {
    let dir = tempfile::tempdir().unwrap();
    let (_ca, server_cert) = generate_ca_and_server();
    let cert = dir.path().join("server.pem");
    let key = dir.path().join("server.key");
    write_file(&cert, &server_cert.cert_pem);
    write_file(&key, &server_cert.key_pem);

    let web = dir.path().join("web");
    write_web_fixture(&web);
    let inside_db = web.join("clowder.db");
    let password = "a valid password";
    init_account(&inside_db, "admin", password);
    let output = command_output(
        &[
            "serve",
            "--database",
            inside_db.to_str().unwrap(),
            "--port",
            "0",
            "--cert",
            cert.to_str().unwrap(),
            "--key",
            key.to_str().unwrap(),
            "--web-dir",
            web.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("数据库"), "stderr: {stderr}");
    assert!(stderr.contains("Web"), "stderr: {stderr}");
    assert!(
        stderr.contains("移出") || stderr.contains("分开"),
        "error should give actionable guidance: {stderr}"
    );
    assert!(
        !stderr.contains(password),
        "error must not leak secrets: {stderr}"
    );
    assert!(!stderr.contains("listening on"));

    // A private key inside the static root is rejected too.
    let web_key = dir.path().join("web-key");
    write_web_fixture(&web_key);
    let key_inside = web_key.join("server.key");
    write_file(&key_inside, &server_cert.key_pem);
    let db = dir.path().join("outside.db");
    init_account(&db, "admin", password);
    let output = command_output(
        &[
            "serve",
            "--database",
            db.to_str().unwrap(),
            "--port",
            "0",
            "--cert",
            cert.to_str().unwrap(),
            "--key",
            key_inside.to_str().unwrap(),
            "--web-dir",
            web_key.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("私钥"), "stderr: {stderr}");
    assert!(stderr.contains("Web"), "stderr: {stderr}");
    assert!(
        !stderr.contains(password),
        "error must not leak secrets: {stderr}"
    );
    assert!(!stderr.contains("listening on"));

    #[cfg(unix)]
    {
        // A database symlink located inside the static root would place SQLite
        // sidecar files there, so the alias path itself must be rejected.
        let private = dir.path().join("private");
        std::fs::create_dir_all(&private).unwrap();
        let real_db = private.join("real.db");
        init_account(&real_db, "admin", password);
        let web_alias_db = dir.path().join("web-alias-db");
        write_web_fixture(&web_alias_db);
        std::os::unix::fs::symlink(&real_db, web_alias_db.join("link.db")).unwrap();
        let output = command_output(
            &[
                "serve",
                "--database",
                web_alias_db.join("link.db").to_str().unwrap(),
                "--port",
                "0",
                "--cert",
                cert.to_str().unwrap(),
                "--key",
                key.to_str().unwrap(),
                "--web-dir",
                web_alias_db.to_str().unwrap(),
            ],
            &[],
        );
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("数据库"), "stderr: {stderr}");
        assert!(stderr.contains("Web"), "stderr: {stderr}");
        assert!(!stderr.contains("listening on"));

        // Symlinked Web root aliases resolve to the same canonical directory.
        let real_web = dir.path().join("real-web");
        write_web_fixture(&real_web);
        let db_in_real_web = real_web.join("clowder.db");
        init_account(&db_in_real_web, "admin", password);
        let web_link = dir.path().join("web-link");
        std::os::unix::fs::symlink(&real_web, &web_link).unwrap();
        let output = command_output(
            &[
                "serve",
                "--database",
                db_in_real_web.to_str().unwrap(),
                "--port",
                "0",
                "--cert",
                cert.to_str().unwrap(),
                "--key",
                key.to_str().unwrap(),
                "--web-dir",
                web_link.to_str().unwrap(),
            ],
            &[],
        );
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("数据库"), "stderr: {stderr}");
        assert!(stderr.contains("Web"), "stderr: {stderr}");
        assert!(!stderr.contains("listening on"));
    }
}

#[test]
fn serve_and_init_reject_unknown_or_future_schema_versions_without_touching_header() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let (_ca, server_cert) = generate_ca_and_server();
    let cert = dir.path().join("server.pem");
    let key = dir.path().join("server.key");
    write_file(&cert, &server_cert.cert_pem);
    write_file(&key, &server_cert.key_pem);
    let web = dir.path().join("web");
    write_web_fixture(&web);
    let db = dir.path().join("future.db");
    init_account(&db, "admin", "a valid password");
    let hash_before = {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("PRAGMA user_version = 42;").unwrap();
        conn.query_row(
            "SELECT password_hash FROM accounts WHERE username = 'admin'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    };

    let output = command_output(
        &[
            "serve",
            "--database",
            db.to_str().unwrap(),
            "--port",
            "0",
            "--cert",
            cert.to_str().unwrap(),
            "--key",
            key.to_str().unwrap(),
            "--web-dir",
            web.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("版本"), "stderr: {stderr}");
    assert!(stderr.contains("42"), "stderr: {stderr}");
    assert!(!stderr.contains("listening on"));

    // `init` must also refuse and leave the header untouched.
    let mut child = std::process::Command::new(BIN)
        .args([
            "init",
            "--database",
            db.to_str().unwrap(),
            "--username",
            "other",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"another valid password\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("版本"), "stderr: {stderr}");

    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 42, "future header must be preserved");
        let hash_after: String = conn
            .query_row(
                "SELECT password_hash FROM accounts WHERE username = 'admin'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            hash_after, hash_before,
            "existing accounts must be preserved"
        );
        let other: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM accounts WHERE username = 'other'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(other, 0);
    }

    // Unknown negative version is rejected too and preserves the unrelated table.
    let unknown = dir.path().join("unknown.db");
    {
        let conn = rusqlite::Connection::open(&unknown).unwrap();
        conn.execute_batch(
            "CREATE TABLE keep_me (id INTEGER PRIMARY KEY, note TEXT);
             INSERT INTO keep_me (note) VALUES ('untouched');
             PRAGMA user_version = -5;",
        )
        .unwrap();
    }
    let output = command_output(
        &[
            "serve",
            "--database",
            unknown.to_str().unwrap(),
            "--port",
            "0",
            "--cert",
            cert.to_str().unwrap(),
            "--key",
            key.to_str().unwrap(),
            "--web-dir",
            web.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("版本"), "stderr: {stderr}");
    assert!(!stderr.contains("listening on"));
    let _ = hash_before;
    {
        let conn = rusqlite::Connection::open(&unknown).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, -5, "unknown header must be preserved");
        let note: String = conn
            .query_row("SELECT note FROM keep_me WHERE id = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(note, "untouched");
    }
}

#[test]
fn serve_rejects_wal_unrelated_database_without_checkpointing_or_removing_sidecars() {
    let dir = tempfile::tempdir().unwrap();
    let (_ca, server_cert) = generate_ca_and_server();
    let cert = dir.path().join("server.pem");
    let key = dir.path().join("server.key");
    write_file(&cert, &server_cert.cert_pem);
    write_file(&key, &server_cert.key_pem);
    let web = dir.path().join("web");
    write_web_fixture(&web);

    let db = dir.path().join("wal-unrelated.db");
    let mut wal_name = db.as_os_str().to_os_string();
    wal_name.push("-wal");
    let wal = std::path::PathBuf::from(wal_name);
    let mut shm_name = db.as_os_str().to_os_string();
    shm_name.push("-shm");
    let shm = std::path::PathBuf::from(shm_name);
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA wal_autocheckpoint = 0;
         CREATE TABLE keep_me (id INTEGER PRIMARY KEY, note TEXT);
         INSERT INTO keep_me (note) VALUES ('main');
         PRAGMA user_version = 1;
         PRAGMA wal_checkpoint(TRUNCATE);
         INSERT INTO keep_me (note) VALUES ('in-wal');",
    )
    .unwrap();
    assert!(
        wal.is_file() && shm.is_file(),
        "WAL fixture sidecars must exist"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for (path, mode) in [(&db, 0o640), (&wal, 0o600), (&shm, 0o644)] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    }
    let before = [
        std::fs::read(&db).unwrap(),
        std::fs::read(&wal).unwrap(),
        std::fs::read(&shm).unwrap(),
    ];
    #[cfg(unix)]
    let modes_before = {
        use std::os::unix::fs::PermissionsExt;
        [
            std::fs::metadata(&db).unwrap().permissions().mode() & 0o777,
            std::fs::metadata(&wal).unwrap().permissions().mode() & 0o777,
            std::fs::metadata(&shm).unwrap().permissions().mode() & 0o777,
        ]
    };

    let output = command_output(
        &[
            "serve",
            "--database",
            db.to_str().unwrap(),
            "--port",
            "0",
            "--cert",
            cert.to_str().unwrap(),
            "--key",
            key.to_str().unwrap(),
            "--web-dir",
            web.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("版本"), "stderr: {stderr}");
    assert!(stderr.contains("保持不变"), "stderr: {stderr}");
    assert!(!stderr.contains("listening on"));
    assert!(wal.exists(), "existing -wal sidecar must not be deleted");
    assert!(shm.exists(), "existing -shm sidecar must not be deleted");
    let after = [
        std::fs::read(&db).unwrap(),
        std::fs::read(&wal).unwrap(),
        std::fs::read(&shm).unwrap(),
    ];
    assert_eq!(
        after, before,
        "serve must not checkpoint or modify WAL database"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let modes_after = [
            std::fs::metadata(&db).unwrap().permissions().mode() & 0o777,
            std::fs::metadata(&wal).unwrap().permissions().mode() & 0o777,
            std::fs::metadata(&shm).unwrap().permissions().mode() & 0o777,
        ];
        assert_eq!(
            modes_after, modes_before,
            "existing permissions must be preserved"
        );
    }
    drop(conn);
}

#[test]
fn serve_rejects_wal_current_v2_database_with_future_wal_version_without_touching_files() {
    let dir = tempfile::tempdir().unwrap();
    let (_ca, server_cert) = generate_ca_and_server();
    let cert = dir.path().join("server.pem");
    let key = dir.path().join("server.key");
    write_file(&cert, &server_cert.cert_pem);
    write_file(&key, &server_cert.key_pem);
    let web = dir.path().join("web");
    write_web_fixture(&web);
    let db = dir.path().join("wal-current-v2.db");
    init_account(&db, "admin", "a valid password");
    let mut wal_name = db.as_os_str().to_os_string();
    wal_name.push("-wal");
    let wal = std::path::PathBuf::from(wal_name);
    let mut shm_name = db.as_os_str().to_os_string();
    shm_name.push("-shm");
    let shm = std::path::PathBuf::from(shm_name);
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA wal_autocheckpoint = 0;
         PRAGMA user_version = 4;",
    )
    .unwrap();
    assert!(
        wal.is_file() && shm.is_file(),
        "WAL fixture sidecars must exist"
    );
    let main_header = std::fs::read(&db).unwrap();
    assert_eq!(&main_header[18..20], &[2, 2], "main header must be WAL");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for (path, mode) in [(&db, 0o640), (&wal, 0o600), (&shm, 0o644)] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    }
    let before = [
        std::fs::read(&db).unwrap(),
        std::fs::read(&wal).unwrap(),
        std::fs::read(&shm).unwrap(),
    ];
    #[cfg(unix)]
    let modes_before = {
        use std::os::unix::fs::PermissionsExt;
        [
            std::fs::metadata(&db).unwrap().permissions().mode() & 0o777,
            std::fs::metadata(&wal).unwrap().permissions().mode() & 0o777,
            std::fs::metadata(&shm).unwrap().permissions().mode() & 0o777,
        ]
    };

    let output = command_output(
        &[
            "serve",
            "--database",
            db.to_str().unwrap(),
            "--port",
            "0",
            "--cert",
            cert.to_str().unwrap(),
            "--key",
            key.to_str().unwrap(),
            "--web-dir",
            web.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("WAL"), "stderr: {stderr}");
    assert!(stderr.contains("不支持"), "stderr: {stderr}");
    assert!(stderr.contains("保持不变"), "stderr: {stderr}");
    assert!(!stderr.contains("listening on"));
    assert!(wal.exists(), "existing -wal sidecar must not be deleted");
    assert!(shm.exists(), "existing -shm sidecar must not be deleted");
    let after = [
        std::fs::read(&db).unwrap(),
        std::fs::read(&wal).unwrap(),
        std::fs::read(&shm).unwrap(),
    ];
    assert_eq!(
        after, before,
        "serve must not checkpoint or modify a WAL database"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let modes_after = [
            std::fs::metadata(&db).unwrap().permissions().mode() & 0o777,
            std::fs::metadata(&wal).unwrap().permissions().mode() & 0o777,
            std::fs::metadata(&shm).unwrap().permissions().mode() & 0o777,
        ];
        assert_eq!(
            modes_after, modes_before,
            "existing permissions must be preserved"
        );
    }
    drop(conn);
}

#[test]
fn check_db_requires_an_explicit_cold_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("clowder.db");
    let path = file.to_str().unwrap();
    for args in [
        &["check-db"][..],
        &["check-db", "--snapshot", "clowder.db"],
        &["check-db", "--snapshot", path, "--snapshot", path],
    ] {
        let output = command_output(args, &[("CLOWDER_DATABASE", path)]);
        assert_eq!(output.status.code(), Some(2));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(path));
    }
    assert!(!file.exists());
    init_account(&file, "admin", "a valid password");
    let before = std::fs::read(&file).unwrap();
    let output = command_output(&["check-db", "--snapshot", path], &[]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("未检查"));
    assert_eq!(std::fs::read(file).unwrap(), before);
}
