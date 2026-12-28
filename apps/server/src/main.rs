mod logging;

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
        Command::MigrateDb { snapshot, output } => {
            clowder_server::db::migrate_snapshot(&snapshot, &output)
        }
        Command::Version => {
            println!("{}", Command::version_line());
            ExitCode::SUCCESS
        }
        Command::Init(args) => report(init::run_init(args)),
        Command::Serve(args) => {
            logging::init();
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

fn report(result: Result<(), clowder_server::error::CliError>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}", error.message);
            ExitCode::from(error.code)
        }
    }
}
