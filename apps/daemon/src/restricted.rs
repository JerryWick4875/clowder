//! Foreground Windows trial with an explicit, single OpenCode instance.
use std::ffi::OsString;
use std::process::ExitCode;

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
const UNAVAILABLE: &str = "Windows x64 仅限隔离试用配对和前台连接，可显式启动 Agent（仅 OpenCode 2.5.1），受控模型可用于前台直聊，暂不支持文件、Git、审批、提问、停止、委派、Bot、MCP 和冷备。";
#[cfg(all(not(test), not(target_arch = "x86_64")))]
const UNAVAILABLE: &str = "当前平台暂不支持配对、连接、启动 Agent、文件、Git、MCP 和冷备。";

#[cfg(all(windows, target_arch = "x86_64"))]
mod foreground;
#[cfg(all(windows, target_arch = "x86_64"))]
const ONLINE: &str = "pair --server <HTTPS> --ca-cert <PEM> --device <设备名> --state-dir <私有目录>（邀请仅通过标准输入管道提供）\nconnect --server <HTTPS> --ca-cert <PEM> --state-dir <私有目录> [--inspect-root <本地合成目录> --opencode-instance <实例 JSON 绝对路径>]（Ctrl+C 退出）";

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
const USAGE: &str = "check-instances --inspect-root <本地合成目录> [--explain]";

pub fn run(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let first = args.next().unwrap_or_else(|| "--help".into());
    match first.to_str() {
        Some("--help") if args.next().is_none() => {
            println!(
                "{} Windows 前台试用\n用法：{} [--help | --version]\n{UNAVAILABLE}",
                super::NAME,
                super::NAME
            );
            #[cfg(all(windows, target_arch = "x86_64"))]
            println!(
                "{ONLINE}\n{USAGE}\n从标准输入读取单个 OpenCode 实例的 JSON。加 --explain 查看版本、平台、自检结果与支持范围。"
            );
            ExitCode::SUCCESS
        }
        Some("--version") if args.next().is_none() => {
            println!("{}", super::version_line());
            ExitCode::SUCCESS
        }
        #[cfg(all(windows, target_arch = "x86_64"))]
        Some("check-instances") => {
            match inspection(args, |scope| {
                clowder_daemon::targets::inspect_windows_instance(scope, std::io::stdin().lock())
            }) {
                Ok(message) => {
                    println!("{message}");
                    ExitCode::SUCCESS
                }
                Err(message) => {
                    eprintln!("{message}");
                    ExitCode::FAILURE
                }
            }
        }
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        Some("check-instances") => {
            eprintln!("当前平台不支持实例检查。{UNAVAILABLE}");
            ExitCode::FAILURE
        }
        #[cfg(all(windows, target_arch = "x86_64"))]
        Some(command @ ("pair" | "connect")) => {
            let Ok(options) = foreground_options(command == "pair", args) else {
                eprintln!("{ONLINE}");
                return ExitCode::FAILURE;
            };
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                eprintln!("无法启动异步运行时。");
                return ExitCode::FAILURE;
            };
            crate::report(runtime.block_on(foreground::run(options)))
        }
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        Some("pair" | "connect") => {
            eprintln!("{UNAVAILABLE}");
            ExitCode::FAILURE
        }
        Some("check-db" | "migrate-db" | "mcp-bridge") => {
            eprintln!("{UNAVAILABLE}");
            ExitCode::FAILURE
        }
        _ => {
            eprintln!("参数无效，请运行 {} --help 查看用法。", super::NAME);
            ExitCode::from(2)
        }
    }
}

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
fn inspection(
    mut args: impl Iterator<Item = OsString>,
    inspect: impl FnOnce(&std::ffi::OsStr) -> Result<(), &'static str>,
) -> Result<String, String> {
    let (Some(flag), Some(scope)) = (args.next(), args.next()) else {
        return Err(USAGE.to_owned());
    };
    if flag != "--inspect-root" || scope.is_empty() || scope.as_encoded_bytes().starts_with(b"-") {
        return Err(USAGE.to_owned());
    }
    match args.next() {
        None => inspect(&scope)
            .map(|()| "账号与路径离线核验通过，未启动程序或检查模型。".to_owned())
            .map_err(|field| format!("离线核验未通过，请核对 {field}。")),
        Some(option) if option == "--explain" && args.next().is_none() => {
            let report = |status: &str| {
                format!(
                    "{} · Windows x64\nOpenCode 实例离线自检{status}\n离线自检不验证启动和模型，也不启用直聊。\n{UNAVAILABLE}",
                    super::version_line()
                )
            };
            inspect(&scope)
                .map(|()| report("通过，账号、目录和程序文件可用。"))
                .map_err(|field| report(&format!("未通过，实例不可用，请核对 {field}。")))
        }
        _ => Err(USAGE.to_owned()),
    }
}

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
struct Options {
    server: String,
    ca_cert: String,
    state_dir: String,
    device: Option<String>,
    launch: Option<(String, String)>,
}

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
fn foreground_options(pair: bool, mut args: impl Iterator<Item = OsString>) -> Result<Options, ()> {
    let (mut server, mut ca_cert, mut state_dir, mut device) = (None, None, None, None);
    let (mut scope, mut instance) = (None, None);
    while let Some(key) = args.next() {
        let field = match key.to_str() {
            Some("--server") => &mut server,
            Some("--ca-cert") => &mut ca_cert,
            Some("--state-dir") => &mut state_dir,
            Some("--device") if pair => &mut device,
            Some("--inspect-root") if !pair => &mut scope,
            Some("--opencode-instance") if !pair => &mut instance,
            _ => return Err(()),
        };
        let value = args.next().ok_or(())?.into_string().map_err(|_| ())?;
        if value.trim().is_empty() || value.starts_with('-') || field.replace(value).is_some() {
            return Err(());
        }
    }
    if pair && device.is_none() {
        return Err(());
    }
    Ok(Options {
        server: server.ok_or(())?,
        ca_cert: ca_cert.ok_or(())?,
        state_dir: state_dir.ok_or(())?,
        device,
        launch: match (scope, instance) {
            (Some(scope), Some(instance)) => Some((scope, instance)),
            (None, None) => None,
            _ => return Err(()),
        },
    })
}

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
fn launch_error(reason: &str) -> &str {
    match reason {
        "binary" => {
            "请核对 binary，程序须为合成目录内可读取和执行的原生 OpenCode EXE，不能使用链接或包装器。"
        }
        "allowed_directories" => "请核对 allowed_directories，工作目录须在合成目录内且可访问。",
        "system_account" => "实例的 system_account 必须与已配对的本机普通账号一致。",
        "root" => "请核对 root，实例根目录须在合成目录内且可读写。",
        "instances" => {
            "请核对 instances，只允许一个 OpenCode 实例声明，不接受附加参数、环境变量或配置来源。"
        }
        "--inspect-root" => "请核对 --inspect-root，合成目录必须位于本地固定 NTFS 卷。",
        _ => reason,
    }
}

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
fn foreground_upgrade(
    url: &str,
    credential: &str,
    direct: bool,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, crate::wire::ConnectFailure> {
    let mut request = crate::wire::upgrade(url, credential)?;
    if direct {
        request.headers_mut().insert(
            clowder_protocol::DAEMON_CAPABILITIES_HEADER,
            tokio_tungstenite::tungstenite::http::HeaderValue::from_static(
                clowder_protocol::DAEMON_CAPABILITY_WINDOWS_DIRECT_CHAT,
            ),
        );
    }
    Ok(request)
}

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
fn presence_reply(text: &str, environment_id: &str, account: &str) -> Option<String> {
    use clowder_protocol::{
        StrictJson, TARGET_ACTION_LIST_INSTANCES, TARGET_REQUEST_TYPE, TARGET_RESPONSE_TYPE,
        TargetRequest,
    };
    let StrictJson(request): StrictJson<TargetRequest> = serde_json::from_str(text).ok()?;
    if request.message_type != TARGET_REQUEST_TYPE || request.environment_id != environment_id {
        return None;
    }
    let error = if request.expected_system_account.as_deref() != Some(account) {
        Some("execution_account_mismatch")
    } else if request.action != TARGET_ACTION_LIST_INSTANCES {
        Some("instance_not_found")
    } else {
        None
    };
    Some(
        serde_json::json!({
            "type": TARGET_RESPONSE_TYPE, "request_id":request.request_id,
            "environment_id":environment_id, "action":request.action,
            "instance_id":request.instance_id, "directory":request.directory,
            "ok":error.is_none(), "instances":[], "error":error
        })
        .to_string(),
    )
}

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
fn bound(
    identity: &crate::pairing::Identity,
    server: &str,
    account: &str,
    device: Option<&str>,
) -> bool {
    identity.server == server
        && identity.system_account == account
        && !identity.environment_id.is_empty()
        && !identity.device_name.is_empty()
        && device.is_none_or(|name| name == identity.device_name)
        && identity.credential.len() >= 32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreground_commands_require_explicit_trust_and_state_without_account_or_tool_overrides() {
        let common = [
            "--server",
            "https://local",
            "--ca-cert",
            r"C:\ca.pem",
            "--state-dir",
            r"C:\state",
        ];
        let parse = |pair, extra: &[&str]| {
            foreground_options(pair, common.iter().chain(extra).map(OsString::from))
        };
        assert_eq!(
            parse(true, &["--device", "test"])
                .unwrap()
                .device
                .as_deref(),
            Some("test")
        );
        let connect = parse(false, &[]).unwrap();
        assert!(connect.device.is_none());
        let launch = [
            "--inspect-root",
            r"C:\trial",
            "--opencode-instance",
            r"C:\trial\i.json",
        ];
        assert!(connect.launch.is_none());
        assert_eq!(
            parse(false, &launch).unwrap().launch,
            Some((r"C:\trial".into(), r"C:\trial\i.json".into()))
        );
        for extra in [&launch[..2], &launch[2..]] {
            assert!(parse(false, extra).is_err());
        }
        assert!(
            parse(
                true,
                &[
                    "--device", "test", launch[0], launch[1], launch[2], launch[3]
                ]
            )
            .is_err()
        );
        assert_eq!(connect.server, "https://local");
        assert_eq!(connect.ca_cert, r"C:\ca.pem");
        assert_eq!(connect.state_dir, r"C:\state");
        assert!(parse(true, &[]).is_err());
        for extra in [
            ["--account", "other"],
            ["--instances", "file"],
            ["--invite", "private"],
            ["--server", "https://other"],
            ["--device", "test"],
        ] {
            assert!(parse(false, &extra).is_err());
            assert!(parse(true, &["--device", "test", extra[0], extra[1]]).is_err());
        }
        for missing in 0..3 {
            assert!(
                foreground_options(
                    false,
                    common
                        .chunks(2)
                        .enumerate()
                        .filter(|(i, _)| *i != missing)
                        .flat_map(|(_, e)| e)
                        .map(OsString::from)
                )
                .is_err()
            );
        }
    }

    #[test]
    fn launch_rejection_explains_the_invalid_field() {
        for (field, reason) in [
            ("binary", "程序"),
            ("allowed_directories", "工作目录"),
            ("system_account", "账号"),
            ("instances", "实例声明"),
            ("root", "根目录"),
        ] {
            let message = launch_error(field);
            assert!(message.contains(reason) && message.contains(field));
        }
    }

    #[test]
    fn explain_limits_availability_to_checked_local_resources() {
        let args = ["--inspect-root", r"C:\private", "--explain"]
            .into_iter()
            .map(OsString::from);
        let text = inspection(args, |_| Ok(())).unwrap();
        assert!(text.starts_with(&format!("{} · Windows x64\n", super::super::version_line())));
        for label in [
            "OpenCode 实例离线自检通过",
            "离线自检不验证启动和模型，也不启用直聊",
            "前台直聊",
            "配对",
            "连接",
            "启动 Agent",
            "文件",
            "Git",
            "MCP",
            "冷备",
        ] {
            assert!(text.contains(label), "{label}");
        }
        assert!(!text.contains("private"));
    }

    #[test]
    fn failed_inspection_marks_instance_unavailable_and_names_only_the_field() {
        let args = ["--inspect-root", r"C:\private", "--explain"]
            .into_iter()
            .map(OsString::from);
        let text = inspection(args, |_| Err("binary")).unwrap_err();
        for label in [
            "Windows x64",
            "未通过",
            "实例不可用",
            "binary",
            "不验证启动和模型",
            "暂不支持",
            "文件",
            "Git",
        ] {
            assert!(text.contains(label), "{label}");
        }
        assert!(!text.contains("private"));
    }

    #[test]
    fn invalid_options_never_start_inspection() {
        for args in [
            &["--inspect-root", "--explain"][..],
            &["--inspect-root", "", "--explain"],
            &["--inspect-root", "private", "--explain", "--explain"],
            &["--inspect-root", "private", "--unknown"],
            &["--explain", "--inspect-root", "private"],
        ] {
            let result = inspection(args.iter().map(OsString::from), |_| {
                panic!("unexpected inspection")
            });
            assert!(!result.unwrap_err().contains("private"));
        }
    }

    #[test]
    fn presence_has_no_tool_capabilities_and_refuses_target_actions() {
        let upgrade = |direct| foreground_upgrade("wss://127.0.0.1/", "synthetic", direct).unwrap();
        assert_eq!(
            upgrade(true).headers()[clowder_protocol::DAEMON_CAPABILITIES_HEADER],
            "windows_direct_chat"
        );
        let request = upgrade(false);
        assert!(
            !request
                .headers()
                .contains_key(clowder_protocol::DAEMON_CAPABILITIES_HEADER)
        );
        let target = |action| {
            serde_json::json!({
                "type":"target_request","environment_id":"env","action":action,
                "request_id":"test","expected_system_account":"ordinary"
            })
            .to_string()
        };
        let reply = |text: &str| presence_reply(text, "env", "ordinary");
        let list: clowder_protocol::TargetResponse =
            serde_json::from_str(&reply(&target("list_instances")).unwrap()).unwrap();
        assert!(list.ok && list.instances.is_empty());
        let check: clowder_protocol::TargetResponse =
            serde_json::from_str(&reply(&target("check_directory")).unwrap()).unwrap();
        assert!(!check.ok && check.effective_capabilities().is_none());
        assert!(reply(r#"{"type":"chat_submit"}"#).is_none());
        assert!(reply(r#"{"type":"file_request"}"#).is_none());
    }

    #[test]
    fn refuses_identity_for_a_different_origin_account_or_device() {
        let identity = crate::pairing::Identity {
            server: "https://host".into(),
            device_name: "test".into(),
            environment_id: "env".into(),
            system_account: "local".into(),
            credential: "x".repeat(32),
        };
        assert!(bound(&identity, "https://host", "local", Some("test")));
        assert!(!bound(&identity, "https://another", "local", None));
        assert!(!bound(&identity, "https://host", "other", None));
        assert!(!bound(&identity, "https://host", "local", Some("other")));
    }
}
