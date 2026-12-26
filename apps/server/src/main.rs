use std::env;
use std::process::ExitCode;

use clowder_server::cli::{self, Command};
use clowder_server::init;

fn main() -> ExitCode {
    let command = match cli::parse(env::args_os().skip(1)) {
        Ok(command) => command,
        Err(_) => {
            eprintln!(
                "{} 参数无效，请运行 {} --help 查看用法。",
                cli::NAME,
                cli::NAME
            );
            return ExitCode::from(2);
        }
    };
    match command {
        Command::Help(topic) => {
            println!("{}", Command::help_text(topic));
            ExitCode::SUCCESS
        }
        Command::CheckDb(path) => clowder_server::db::Store::check_snapshot(&path),
        Command::Version => {
            println!("{}", Command::version_line());
            ExitCode::SUCCESS
        }
        Command::Init(args) => report(init::run_init(args)),
        Command::Serve(args) => {
            init_logging();
            let config = match args.resolve() {
                Ok(config) => config,
                Err(error) => {
                    eprintln!("{error}");
                    return ExitCode::from(2);
                }
            };
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("无法启动异步运行时：{error}");
                    return ExitCode::from(1);
                }
            };
            report(runtime.block_on(clowder_server::server::run(config)))
        }
    }
}

fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_target(false)
        .without_time()
        .try_init();
}

fn report(result: Result<(), clowder_server::error::CliError>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}", error.message);
            ExitCode::from(error.code)
        }
    }
}
