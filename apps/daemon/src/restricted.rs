//! No stdin, state, filesystem or runtime access until native checks are approved.
use std::ffi::OsString;
use std::process::ExitCode;

const UNAVAILABLE: &str =
    "Windows 暂不支持账号和路径核验、实例检查、配对、连接、启动 Agent、文件、Git、MCP 和冷备。";

pub fn run(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let first = args.next().unwrap_or_else(|| "--help".into());
    match first.to_str() {
        Some("--help") if args.next().is_none() => {
            println!(
                "{} Windows 构建检查\n用法：{} [--help | --version]\n{UNAVAILABLE}",
                super::NAME,
                super::NAME
            );
            ExitCode::SUCCESS
        }
        Some("--version") if args.next().is_none() => {
            println!("{}", super::version_line());
            ExitCode::SUCCESS
        }
        Some("check-instances" | "pair" | "connect" | "check-db" | "migrate-db" | "mcp-bridge") => {
            eprintln!("{UNAVAILABLE}");
            ExitCode::FAILURE
        }
        _ => {
            eprintln!("参数无效，请运行 {} --help 查看用法。", super::NAME);
            ExitCode::from(2)
        }
    }
}
