//! Only explicit offline inspection can read stdin and inspect local paths.
use std::ffi::OsString;
use std::process::ExitCode;

const UNAVAILABLE: &str =
    "Windows 暂不支持常规实例检查、配对、连接、启动 Agent、文件、Git、MCP 和冷备。";

pub fn run(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let first = args.next().unwrap_or_else(|| "--help".into());
    match first.to_str() {
        Some("--help") if args.next().is_none() => {
            println!(
                "{} Windows 构建检查\n用法：{} [--help | --version]\n{UNAVAILABLE}",
                super::NAME,
                super::NAME
            );
            #[cfg(all(windows, target_arch = "x86_64"))]
            println!(
                "离线核验：check-instances --inspect-root <本地合成目录>，从标准输入读取单个实例的 JSON。"
            );
            ExitCode::SUCCESS
        }
        Some("--version") if args.next().is_none() => {
            println!("{}", super::version_line());
            ExitCode::SUCCESS
        }
        #[cfg(all(windows, target_arch = "x86_64"))]
        Some("check-instances") => {
            if let (Some(flag), Some(scope), None) = (args.next(), args.next(), args.next())
                && flag == "--inspect-root"
            {
                match clowder_daemon::targets::inspect_windows_instance(
                    &scope,
                    std::io::stdin().lock(),
                ) {
                    Ok(()) => {
                        println!("账号与路径离线核验通过，未启动程序或检查模型。");
                        return ExitCode::SUCCESS;
                    }
                    Err(field) => eprintln!("离线核验未通过，请核对 {field}。"),
                }
            } else {
                eprintln!("{UNAVAILABLE}");
            }
            ExitCode::FAILURE
        }
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        Some("check-instances") => {
            eprintln!("{UNAVAILABLE}");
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
