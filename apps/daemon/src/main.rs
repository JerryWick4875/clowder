use std::env;
use std::process::ExitCode;

#[cfg(any(windows, test))]
mod restricted;

const NAME: &str = env!("CARGO_PKG_NAME");

fn version_line() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let protocol = clowder_protocol::PROTOCOL_VERSION;
    format!("{NAME} {version} (protocol {protocol})")
}

#[cfg(windows)]
fn main() -> ExitCode {
    restricted::run(env::args_os().skip(1))
}

#[cfg(unix)]
mod cli;
#[cfg(unix)]
mod connection;
#[cfg(any(unix, all(windows, target_arch = "x86_64")))]
mod error;
#[cfg(any(unix, all(windows, target_arch = "x86_64")))]
mod pairing;
#[cfg(unix)]
mod state;
#[cfg(any(unix, all(windows, target_arch = "x86_64")))]
mod tls;
#[cfg(any(unix, all(windows, target_arch = "x86_64")))]
mod wire;

#[cfg(unix)]
use cli::Command;
#[cfg(any(unix, all(windows, target_arch = "x86_64")))]
use error::DaemonError;

#[cfg(unix)]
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
            println!("{}", version_line());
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

#[cfg(any(unix, all(windows, target_arch = "x86_64")))]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restricted_entry_rejects_missing_options_and_unsupported_commands() {
        let run = |args: &[&str]| restricted::run(args.iter().map(std::ffi::OsString::from));
        for args in [&[][..], &["--help"], &["--version"]] {
            assert_eq!(run(args), ExitCode::SUCCESS);
        }
        for command in [
            "check-instances",
            "pair",
            "connect",
            "check-db",
            "migrate-db",
            "mcp-bridge",
        ] {
            assert_eq!(run(&[command]), ExitCode::FAILURE);
            assert_eq!(run(&[command, "--explain"]), ExitCode::FAILURE);
        }
        for args in [
            &["unexpected"][..],
            &["--version", "extra"],
            &["--help", "extra"],
        ] {
            assert_eq!(run(args), ExitCode::from(2));
        }
    }
}
