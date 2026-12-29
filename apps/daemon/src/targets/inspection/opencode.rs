//! Local Windows OpenCode startup contract.
pub(super) fn environment(
    system: &str,
    home: &str,
    password: &str,
    base: Option<&str>,
    key: Option<&str>,
) -> Result<Vec<u16>, &'static str> {
    let mut vars = std::collections::BTreeMap::from([
        ("SYSTEMROOT", system.to_owned()),
        ("HOME", home.to_owned()),
        ("USERPROFILE", home.to_owned()),
        ("OPENCODE_FLAGS", "litellm".into()),
        ("OPENCODE_PASSWORD", password.to_owned()),
        ("OPENCODE_DISABLE_AUTOUPDATE", "1".into()),
        ("OPENCODE_CONFIG_PROJECT_DISABLE", "1".into()),
        ("OPENCODE_DISABLE_DEFAULT_PLUGINS", "1".into()),
        ("OPENCODE_DISABLE_MODELS_FETCH", "1".into()),
    ]);
    for (name, dir) in [
        ("APPDATA", "roaming"),
        ("LOCALAPPDATA", "local"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_STATE_HOME", "state"),
        ("TMP", "tmp"),
        ("TEMP", "tmp"),
        ("TMPDIR", "tmp"),
    ] {
        vars.insert(name, format!(r"{home}\{dir}"));
    }
    match (base, key) {
        (None, None) => {}
        (Some(url), Some(key))
            if url.strip_prefix("http://127.0.0.1:").is_some_and(|p| {
                p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok_and(|n| n != 0)
            }) && !key.is_empty()
                && key.bytes().all(|b| b.is_ascii_graphic()) =>
        {
            vars.insert("LITELLM_BASE_URL", url.to_owned());
            vars.insert("LITELLM_API_KEY", key.to_owned());
        }
        _ => return Err("请同时提供受控的 LiteLLM 回环地址和测试密钥，或同时移除。"),
    }
    let mut block = Vec::new();
    for (name, value) in vars {
        block.extend(format!("{name}={value}\0").encode_utf16());
    }
    block.push(0);
    Ok(block)
}

// Only a complete 503 can represent startup in progress. Never wait for the
// body of a terminal error, including authentication failures.
pub(super) async fn read_info<B: AsRef<[u8]>>(
    status: u16,
    body: impl Future<Output = Result<B, &'static str>>,
) -> Result<Option<serde_json::Value>, &'static str> {
    match status {
        200 => serde_json::from_slice(body.await?.as_ref())
            .map(Some)
            .map_err(|_| "OpenCode 未返回就绪信息。"),
        503 => {
            body.await?;
            Ok(None)
        }
        _ => Err(match status {
            401 => "OpenCode 临时认证失败。",
            403 => "OpenCode 拒绝访问（403）。",
            404 => "OpenCode 缺少就绪接口（404）。",
            429 => "OpenCode 就绪接口限流（429）。",
            500 => "OpenCode 就绪接口内部错误（500）。",
            502 => "OpenCode 就绪接口响应异常（502）。",
            504 => "OpenCode 就绪接口超时（504）。",
            _ => "OpenCode 就绪接口返回非 200 状态。",
        }),
    }
}

pub(super) async fn wait_ready(
    pid: u32,
    home: &str,
    running: impl Fn() -> bool,
    mut listener: impl FnMut() -> Result<Option<u16>, &'static str>,
    mut info: impl AsyncFnMut(u16) -> Result<Option<serde_json::Value>, &'static str>,
) -> Result<u16, &'static str> {
    use tokio::time::{Duration, Instant, sleep, timeout_at};
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut timeout_reason = "OpenCode 启动超时，无法确认就绪。";
    timeout_at(deadline, async {
        let mut expected_port = None;
        while running() {
            let current = listener()?;
            if expected_port.is_some() && current != expected_port {
                return Err("OpenCode 启动时监听地址发生变化。");
            }
            if let Some(port) = current {
                // Tokio can poll the inner future once at the deadline.
                if Instant::now() >= deadline {
                    return Err(timeout_reason);
                }
                let Some(report) = info(port).await? else {
                    if !running() {
                        break;
                    }
                    expected_port = Some(port);
                    timeout_reason = "OpenCode 启动超时，最近一次就绪检查返回 503。";
                    sleep(Duration::from_millis(100)).await;
                    continue;
                };
                verify_info(&report, pid, port, home)?;
                if Instant::now() >= deadline {
                    return Err("OpenCode 启动超时，无法确认就绪。");
                }
                if running() {
                    return Ok(port);
                }
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
        Err("OpenCode 启动后意外退出。")
    })
    .await
    .map_err(|_| timeout_reason)?
}

fn verify_info(
    info: &serde_json::Value,
    pid: u32,
    port: u16,
    home: &str,
) -> Result<(), &'static str> {
    if info["pid"] != pid {
        return Err("OpenCode 进程号不符。");
    }
    if info["version"] != "2.5.1" {
        return Err("OpenCode 版本不符。");
    }
    if info["urls"] != serde_json::json!([format!("http://127.0.0.1:{port}")]) {
        return Err("OpenCode 监听地址不符。");
    }
    if let Some(path) = info["paths"]["tmp"].as_str() {
        if !path.starts_with(home) {
            return Err("OpenCode 临时目录不在本次实例目录内。");
        }
    } else {
        return Err("OpenCode 未报告临时目录。");
    }
    if info["paths"]["tmp"] != format!(r"{home}\tmp\opencode") {
        return Err("OpenCode 临时目录不符。");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn reply(
        response: Result<(u16, &str), &'static str>,
    ) -> Result<Option<serde_json::Value>, &'static str> {
        let (status, body) = response?;
        read_info(status, async { Ok(body) }).await
    }

    #[tokio::test(start_paused = true)]
    async fn rejects_unauthorized_headers_immediately_and_incomplete_503_bodies() {
        let stalled = async {
            tokio::time::sleep(tokio::time::Duration::from_secs(10)).await;
            Ok("")
        };
        let start = tokio::time::Instant::now();
        assert!(read_info(401, stalled).await.unwrap_err().contains("认证"));
        assert!(start.elapsed().is_zero());
        let broken = async { Err::<&str, _>("body failure") };
        assert_eq!(read_info(503, broken).await, Err("body failure"));
    }

    #[tokio::test(start_paused = true)]
    async fn exits_during_info_abort_before_another_wait_or_request() {
        let start = tokio::time::Instant::now();
        let running = std::cell::Cell::new(true);
        let result = wait_ready(
            200,
            r"C:\run",
            || running.get(),
            || Ok(Some(3000)),
            async |_| {
                running.set(false);
                reply(Ok((503, "starting"))).await
            },
        )
        .await;
        assert!(result.unwrap_err().contains("退出"));
        assert!(start.elapsed().is_zero());
    }

    #[tokio::test(start_paused = true)]
    async fn never_retries_other_failures_or_replaces_a_listener_after_503() {
        for failure in [
            Ok((401, "")),
            Ok((403, "")),
            Ok((404, "")),
            Ok((429, "")),
            Ok((500, "")),
            Ok((502, "")),
            Ok((504, "")),
            Ok((200, "{}")),
            Err("connection failure"),
        ] {
            let mut replies = [Ok((503, "starting")), failure].into_iter();
            let result = wait_ready(
                200,
                r"C:\run",
                || true,
                || Ok(Some(3000)),
                async |_| reply(replies.next().unwrap()).await,
            )
            .await;
            assert!(result.is_err());
            assert!(replies.next().is_none());
        }

        for second in [None, Some(3001)] {
            let mut ports = [Some(3000), second].into_iter();
            let mut replies = [Ok((503, "starting"))].into_iter();
            let result = wait_ready(
                200,
                r"C:\run",
                || true,
                || Ok(ports.next().unwrap()),
                async |_| reply(replies.next().unwrap()).await,
            )
            .await;
            assert!(result.unwrap_err().contains("监听"));
            assert!(ports.next().is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn persistent_503_uses_the_original_deadline_including_listener_startup() {
        use tokio::time::{Duration, Instant};
        let start = Instant::now();
        let mut calls = 0;
        let result = wait_ready(
            200,
            r"C:\run",
            || true,
            || Ok((start.elapsed() >= Duration::from_secs(29)).then_some(3000)),
            async |_| {
                calls += 1;
                reply(Ok((503, "starting"))).await
            },
        )
        .await;
        assert_eq!(start.elapsed(), Duration::from_secs(30));
        assert_eq!(calls, 10);
        assert!(result.unwrap_err().contains("503"));
    }

    #[tokio::test(start_paused = true)]
    async fn starts_when_the_same_listener_returns_503_then_verified_info() {
        let mut replies = [
            (503, "starting"),
            (200, r#"{"version":"2.5.1","pid":200,"urls":["http://127.0.0.1:3000"],"paths":{"tmp":"C:\\run\\tmp\\opencode"}}"#)
        ].into_iter();
        let start = tokio::time::Instant::now();
        wait_ready(
            200,
            r"C:\run",
            || true,
            || Ok(Some(3000)),
            async |port| {
                assert_eq!(port, 3000);
                reply(Ok(replies.next().unwrap())).await
            },
        )
        .await
        .unwrap();
        assert!(replies.next().is_none());
        assert_eq!(start.elapsed(), std::time::Duration::from_millis(100));
    }

    #[test]
    fn ready_only_for_this_process_address_version_and_run_directory() {
        let mut info = serde_json::json!({"version":"2.5.1","pid":200,"urls":["http://127.0.0.1:3000"],"paths":{"tmp":r"C:\测试\tmp\opencode"}});
        let ready = |v: &serde_json::Value| verify_info(v, 200, 3000, r"C:\测试");
        assert!(ready(&info).is_ok());
        for (key, value) in [
            ("pid", serde_json::json!(201)),
            ("version", serde_json::json!("2.5.2")),
            ("urls", serde_json::json!(["http://127.0.0.1:3001"])),
            (
                "urls",
                serde_json::json!(["http://127.0.0.1:3000", "http://0.0.0.0:3000"]),
            ),
            ("paths", serde_json::json!({"tmp":r"C:\other\tmp\opencode"})),
        ] {
            let orig = info[key].take();
            info[key] = value;
            assert!(ready(&info).is_err());
            info[key] = orig;
        }
    }
}
#[cfg(test)]
#[test]
fn child_accepts_model_settings_only_as_a_loopback_pair() {
    let key = "x".repeat(12);
    let env = |base, secret| environment(r"C:\Windows", r"C:\run", "temporary", base, secret);
    let minimal = String::from_utf16(&env(None, None).unwrap()).unwrap();
    assert!(minimal.ends_with("\0\0"));
    assert!(!minimal.contains("LITELLM"));
    for name in [
        "USERPROFILE",
        "HOME",
        "APPDATA",
        "LOCALAPPDATA",
        "XDG_CONFIG_HOME",
        "XDG_STATE_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "TMP",
        "TEMP",
        "TMPDIR",
    ] {
        assert!(
            minimal
                .split('\0')
                .any(|s| s.starts_with(&format!(r"{name}=C:\run")))
        );
    }
    for bad in [
        None,
        Some("http://localhost:80"),
        Some("http://127.0.0.1:0"),
        Some("http://127.0.0.1:81/"),
        Some("http://127.0.0.1:99@elsewhere"),
    ] {
        assert!(env(bad, Some(&key)).is_err());
    }
    let local = Some("http://127.0.0.1:4040");
    assert!(env(local, None).is_err());
    assert!(env(local, Some(&key)).is_ok());
}
