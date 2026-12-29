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

fn start_lan(fixture: &Fixture, https_port: Option<u16>, ttl: u64) -> TestServer {
    let mut opts = StartOptions::new(
        fixture.db.clone(),
        fixture.cert.clone(),
        fixture.key.clone(),
        fixture.web.clone(),
        fixture.ca.ca_pem.clone(),
    );
    opts.extra_args = vec![
        "--http".into(),
        "--session-ttl-secs".into(),
        ttl.to_string(),
    ];
    if let Some(port) = https_port {
        opts.extra_args.push(format!("--https-port={port}"));
    } else {
        opts.extra_args.push("--use-env-tls".into());
    }
    TestServer::start(opts)
}

fn lan_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

#[tokio::test]
async fn lan_web_explicit_bind_and_host() {
    let f = Fixture::new();
    let server = start_lan(&f, None, 60);
    assert_eq!(server.addr.ip().to_string(), "127.0.0.1");
    assert!(server.logs().contains("明文"));
    let client = lan_client();
    let origin = format!("http://{}", server.addr);
    let url = format!("{origin}/api/lan-web");
    let response = client.get(&url).send().await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap(),
        serde_json::json!({"http":true, "https_port":null})
    );
    let web = client.get(&origin).send().await.unwrap();
    assert_eq!(web.status(), 200);
    assert!(!web.headers().contains_key("strict-transport-security"));
    assert!(
        web.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains(&format!("ws://{}", server.addr))
    );
    for (header, value) in [
        ("Host", "localhost"),
        ("Host", "127.0.0.1"),
        ("Origin", "https://127.0.0.1"),
        ("Forwarded", "proto=https"),
        ("X-Forwarded-Host", "127.0.0.1"),
        ("X-Forwarded-For", "127.0.0.1"),
    ] {
        assert_eq!(
            client
                .get(&url)
                .header(header, value)
                .send()
                .await
                .unwrap()
                .status(),
            403,
            "{header}"
        );
    }
    for bind in ["0.0.0.0", "::1", "192.0.2.1", "169.254.1.2", "localhost"] {
        let output = command_output(&["serve", "--http", "--bind", bind], &[]);
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains("IPv4"));
    }
}

async fn browser_login(f: &Fixture, client: &reqwest::Client, origin: &str) -> (String, String) {
    let response = client
        .post(format!("{origin}/api/auth/login"))
        .header("Origin", origin)
        .json(&serde_json::json!({"username": f.username, "password": f.password}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let cookies = set_cookies(&response);
    let secure = origin.starts_with("https:");
    let prefix = if secure { "clowder_" } else { "clowder_lan_" };
    assert_eq!(cookies.len(), 2);
    for cookie in &cookies {
        assert!(cookie.starts_with(prefix) && cookie.contains("SameSite=Strict"));
        assert_eq!(cookie.contains("Secure"), secure);
        assert_eq!(
            cookie.contains("HttpOnly"),
            cookie.starts_with(&format!("{prefix}session="))
        );
    }
    let csrf = response.json::<serde_json::Value>().await.unwrap()["csrf_token"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        cookie_pair(&cookies, &format!("{prefix}csrf"))
            .unwrap()
            .ends_with(&csrf)
    );
    (
        cookie_pair(&cookies, &format!("{prefix}session")).unwrap(),
        csrf,
    )
}

#[tokio::test]
async fn lan_web_session_ws_and_logout() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let f = Fixture::new();
    let server = start_lan(&f, None, 60);
    let client = lan_client();
    let origin = format!("http://{}", server.addr);
    let (cookie, csrf) = browser_login(&f, &client, &origin).await;
    let session = || {
        client
            .get(format!("{origin}/api/auth/session"))
            .header("Cookie", &cookie)
    };
    let restored = session()
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert!(restored["csrf_token"] == csrf && restored["account"]["username"] == f.username);
    let ws = |source: &str| {
        let mut request = format!("ws://{}/api/ws", server.addr)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("Cookie", cookie.parse().unwrap());
        request
            .headers_mut()
            .insert("Origin", source.parse().unwrap());
        tokio_tungstenite::connect_async(request)
    };
    let wrong_origin = format!("https://{}", server.addr);
    assert!(
        matches!(ws(&wrong_origin).await, Err(tokio_tungstenite::tungstenite::Error::Http(response)) if response.status() == 403)
    );
    let (mut stream, _) = ws(&origin).await.unwrap();
    assert_eq!(ws_receive_json(&mut stream).await["type"], "ready");
    assert_eq!(ws_receive_json(&mut stream).await["type"], "directory");
    let logout = |source: &str, token: &str| {
        client
            .post(format!("{origin}/api/auth/logout"))
            .header("Cookie", &cookie)
            .header("Origin", source)
            .header("X-CSRF-Token", token)
    };
    for attempt in [
        logout(&wrong_origin, &csrf),
        logout(&origin, "wrong"),
        logout(&origin, &csrf).header("X-Forwarded-Proto", "https"),
    ] {
        assert_eq!(attempt.send().await.unwrap().status(), 403);
    }
    let response = logout(&origin, &csrf).send().await.unwrap();
    assert_eq!(response.status(), 204);
    let expired = set_cookies(&response);
    assert_eq!(expired.len(), 2);
    assert!(expired.iter().all(|c| c.starts_with("clowder_lan_")
        && c.contains("Max-Age=0")
        && !c.contains("Secure")));
    ws_expect_close(&mut stream, 4401).await;
    assert_eq!(session().send().await.unwrap().status(), 401);
}

#[tokio::test]
async fn http_and_https_sessions_stay_separate() {
    let f = Fixture::new();
    let port = free_port();
    let mut server = start_lan(&f, Some(port), 60);
    let http = format!("http://{}", server.addr);
    let https = format!("https://127.0.0.1:{port}");
    let client = lan_client();
    let secure = f.client();
    let info = client
        .get(format!("{http}/api/lan-web"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        info.json::<serde_json::Value>().await.unwrap(),
        serde_json::json!({"http":true,"https_port":port})
    );
    let (lan, csrf) = browser_login(&f, &client, &http).await;
    let (tls, _) = browser_login(&f, &secure, &https).await;
    let lan_as_tls = lan.replacen("clowder_lan_", "clowder_", 1);
    let tls_as_lan = tls.replacen("clowder_", "clowder_lan_", 1);
    let check = |origin: &str, c: &reqwest::Client, cookie: &str| {
        c.get(format!("{origin}/api/auth/session"))
            .header("Cookie", cookie)
            .send()
    };
    assert_eq!(
        check(&http, &client, &tls_as_lan).await.unwrap().status(),
        401
    );
    assert_eq!(
        check(&https, &secure, &lan_as_tls).await.unwrap().status(),
        401
    );
    let tls_get = |path: &str| {
        secure
            .get(format!("{https}{path}"))
            .header("Cookie", &tls)
            .send()
    };
    assert_eq!(tls_get("/api/lan-web").await.unwrap().status(), 404);
    let invitation = client
        .post(format!("{http}/api/pairing/invitations"))
        .header("Cookie", &lan)
        .header("Origin", &http)
        .header("X-CSRF-Token", &csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(invitation.status(), 201);
    let listing = tls_get("/api/pairing")
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(listing["invitations"].as_array().unwrap().len(), 1);
    server.stop();
    let restarted = start_lan(&f, Some(port), 60);
    let http = format!("http://{}", restarted.addr);
    assert_eq!(check(&http, &client, &lan).await.unwrap().status(), 200);
    assert_eq!(check(&https, &secure, &tls).await.unwrap().status(), 200);
    assert_eq!(
        check(&http, &client, &tls_as_lan).await.unwrap().status(),
        401
    );
    assert_eq!(
        check(&https, &secure, &lan_as_tls).await.unwrap().status(),
        401
    );
    let logout = client
        .post(format!("{http}/api/auth/logout"))
        .header("Cookie", &lan)
        .header("Origin", &http)
        .header("X-CSRF-Token", &csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), 204);
    assert_eq!(check(&http, &client, &lan).await.unwrap().status(), 401);
    assert_eq!(check(&https, &secure, &tls).await.unwrap().status(), 200);
}

#[tokio::test]
async fn http_rejects_machine_and_token_routes() {
    let f = Fixture::new();
    let client = lan_client();
    for port in [None, Some(free_port())] {
        let server = start_lan(&f, port, 60);
        let origin = format!("http://{}", server.addr);
        let (cookie, csrf) = browser_login(&f, &client, &origin).await;
        let browser = |request: reqwest::RequestBuilder| {
            request
                .header("Origin", &origin)
                .header("Cookie", &cookie)
                .header("X-CSRF-Token", &csrf)
        };
        for path in [
            "/api/tokens",
            "/api/capabilities",
            "/api/device/flow",
            "/api/daemon/ws",
        ] {
            assert_eq!(
                browser(client.get(format!("{origin}{path}")))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                403,
                "GET {path}"
            );
        }
        for path in [
            "/api/tokens",
            "/api/tokens/id/revoke",
            "/api/device/flow",
            "/api/device/flow/confirm",
            "/api/device/flow/cancel",
            "/api/device/flow/poll",
            "/api/daemon/pairing/claim",
            "/api/daemon/pairing/status",
            "/api/daemon/pairing/complete",
        ] {
            assert_eq!(
                browser(client.post(format!("{origin}{path}")))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                403,
                "POST {path}"
            );
        }
        if port.is_none() {
            assert_eq!(
                browser(client.post(format!("{origin}/api/pairing/invitations")))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                403
            );
        }
        let list = || client.get(format!("{origin}/api/environments"));
        assert_eq!(
            list().bearer_auth("invalid").send().await.unwrap().status(),
            403
        );
        assert_eq!(list().send().await.unwrap().status(), 401);
        assert_eq!(browser(list()).send().await.unwrap().status(), 200);
        // Expire the only login for this process without waiting for wall time.
        rusqlite::Connection::open(&f.db)
            .unwrap()
            .execute("UPDATE login_sessions SET expires_at = 0", [])
            .unwrap();
        assert_eq!(browser(list()).send().await.unwrap().status(), 401);
    }
}

#[test]
fn lan_web_rejects_incomplete_or_conflicting_listeners() {
    let f = Fixture::new();
    let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = occupied.local_addr().unwrap().port().to_string();
    let cert = f.cert.to_str().unwrap();
    let key = f.key.to_str().unwrap();
    let tls = [("CLOWDER_TLS_CERT", cert), ("CLOWDER_TLS_KEY", key)];
    let bad_tls = [("CLOWDER_TLS_CERT", cert), ("CLOWDER_TLS_KEY", cert)];
    let dual = ["--http", "--https-port", &port];
    for (flags, env, code) in [
        (&dual[1..], &tls[..], 2),
        (&dual[..1], &tls[..], 2),
        (&dual[..], &[][..], 2),
        (&["--http", "--https-port", "0"][..], &tls[..], 2),
        (
            &["--http", "--https-port", &port, "--port", &port][..],
            &tls[..],
            2,
        ),
        (&dual[..], &bad_tls[..], 2),
        (&dual[..], &tls[..], 1),
    ] {
        let mut args = vec![
            "serve",
            "--database",
            f.db.to_str().unwrap(),
            "--web-dir",
            f.web.to_str().unwrap(),
            "--port",
            "0",
        ];
        args.extend_from_slice(flags);
        let out = command_output(&args, env);
        assert_eq!(out.status.code(), Some(code), "{flags:?}");
        assert!(!String::from_utf8_lossy(&out.stderr).contains("listening on"));
    }
}
