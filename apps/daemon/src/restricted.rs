//! Only explicit offline inspection can read stdin and inspect local paths.
use std::ffi::OsString;
use std::process::ExitCode;

const UNAVAILABLE: &str = "Windows 暂不支持配对、连接、启动 Agent、文件、Git、MCP 和冷备。";

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
const USAGE: &str = "check-instances --inspect-root <本地合成目录> [--explain]";

pub fn run(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let first = args.next().unwrap_or_else(|| "--help".into());
    match first.to_str() {
        Some("--help") if args.next().is_none() => {
            println!(
                "{} Windows 离线自检\n用法：{} [--help | --version]\n{UNAVAILABLE}",
                super::NAME,
                super::NAME
            );
            #[cfg(all(windows, target_arch = "x86_64"))]
            println!(
                "{USAGE}\n从标准输入读取单个 OpenCode 实例的 JSON。加 --explain 查看版本、平台、自检结果与支持范围。"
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
        Some("pair" | "connect" | "check-db" | "migrate-db" | "mcp-bridge") => {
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
                    "{} · Windows x64\nOpenCode 实例离线自检{status}\n程序启动和模型未经验证，当前不可用。\n{UNAVAILABLE}",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explain_limits_availability_to_checked_local_resources() {
        let args = ["--inspect-root", r"C:\private", "--explain"]
            .into_iter()
            .map(OsString::from);
        let text = inspection(args, |_| Ok(())).unwrap();
        assert!(text.starts_with(&format!("{} · Windows x64\n", super::super::version_line())));
        for label in [
            "OpenCode 实例离线自检通过",
            "程序启动和模型未经验证，当前不可用",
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
            "未经验证",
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
}
