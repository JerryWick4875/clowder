use std::env;
use std::process::ExitCode;

mod cli;
mod connection;
mod error;
mod pairing;
mod state;
mod tls;

use cli::{Command, NAME};
use error::DaemonError;

fn main() -> ExitCode {
    let command = match cli::parse(env::args_os().skip(1)) {
        Ok(command) => command,
        Err(_) => {
            eprintln!("{} 参数无效，请运行 {} --help 查看用法。", NAME, NAME);
            return ExitCode::from(2);
        }
    };
    match command {
        Command::Help(topic) => {
            println!("{}", Command::help_text(topic));
            ExitCode::SUCCESS
        }
        Command::CheckInstances { explain } => {
            let input = std::io::stdin().lock();
            let result = if explain {
                clowder_daemon::targets::explain_instances(input)
            } else {
                clowder_daemon::targets::check_instances(input)
                    .map(|()| "实例配置通过".to_owned())
                    .map_err(str::to_owned)
            };
            match result {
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
        Command::MigrateDb { snapshot, output } => {
            clowder_daemon::chat::migrate_snapshot(&snapshot, &output)
        }
        Command::CheckDb(path) => clowder_daemon::chat::check_snapshot(&path),
        Command::Version => {
            println!("{}", Command::version_line());
            ExitCode::SUCCESS
        }
        Command::Pair(args) => {
            let state_dir = match state::resolve_state_dir(args.state_dir.clone()) {
                Ok(dir) => dir,
                Err(message) => {
                    eprintln!("{message}");
                    return ExitCode::from(1);
                }
            };
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("无法启动异步运行时：{error}");
                    return ExitCode::from(1);
                }
            };
            report(runtime.block_on(pairing::run_pair(args, state_dir)))
        }
        Command::Connect(args) => {
            let state_dir = match state::resolve_state_dir(args.state_dir.clone()) {
                Ok(dir) => dir,
                Err(message) => {
                    eprintln!("{message}");
                    return ExitCode::from(1);
                }
            };
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("无法启动异步运行时：{error}");
                    return ExitCode::from(1);
                }
            };
            report(runtime.block_on(connection::run_connect(args, state_dir)))
        }
        Command::McpBridge(args) => {
            clowder_daemon::mcp_bridge::run_bridge_cli(args.ipc_fd, args.bootstrap_fd)
        }
    }
}

fn report(result: Result<(), DaemonError>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if !error.message.is_empty() {
                eprintln!("{}", error.message);
            }
            ExitCode::from(error.code)
        }
    }
}
