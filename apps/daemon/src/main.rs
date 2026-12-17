use clowder_protocol::PROTOCOL_VERSION;
use std::{env, process::ExitCode};

const NAME: &str = env!("CARGO_PKG_NAME");
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    match (args.next(), args.next()) {
        (None, None) => help(),
        (Some(flag), None) if flag == "--help" => help(),
        (Some(flag), None) if flag == "--version" => {
            println!("{NAME} {VERSION} (protocol {PROTOCOL_VERSION})");
        }
        _ => {
            eprintln!("{NAME} 参数无效，请运行 {NAME} --help 查看用法。");
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}

fn help() {
    println!("Clowder 守护进程，负责在当前系统账号下管理 Agent 工具。");
    println!("用法：{NAME} [--help | --version]");
    println!("当前仅提供帮助和版本查询。");
}
