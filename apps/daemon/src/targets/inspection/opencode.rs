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
pub(super) fn verify_info(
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
